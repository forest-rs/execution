// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

use super::*;
use crate::asm::{Asm, FunctionSig, ProgramBuilder, Reg};
use crate::host::{Host, HostContext, HostError, SigHash, ValueRef};
use crate::opcode::Opcode;
use crate::trace::{TraceLocation, TraceMask, TraceOutcome, TraceSink};
use crate::value::{Decimal, FuncRef, UnitId, Value};
use crate::vm::{Limits, Trap, Vm};

struct NoHost;
impl Host for NoHost {
    fn call(
        &mut self,
        _: &str,
        _: SigHash,
        _: &[ValueRef<'_>],
        _: &mut [Value],
        _: HostContext<'_, '_>,
    ) -> Result<u64, HostError> {
        panic!("unexpected host call")
    }
}

/// Verifies `program`, keeping only the error of a rejection.
fn verify_owned(program: Program, cfg: &VerifyConfig) -> Result<VerifiedProgram, VerifyError> {
    verify_program_owned(program, cfg).map_err(VerifyError::from)
}

fn program(asm: Asm, args: &[ValueType], returns: &[ValueType]) -> Program {
    let mut builder = ProgramBuilder::new();
    builder
        .push_function_checked(
            asm,
            FunctionSig {
                arg_types: args.into(),
                ret_types: returns.into(),
            },
        )
        .unwrap();
    let p = builder.build();
    Program::decode(&p.encode()).unwrap()
}

fn verify(asm: Asm, args: &[ValueType], returns: &[ValueType]) -> VerifiedProgram {
    verify_owned(program(asm, args, returns), &VerifyConfig::default()).unwrap()
}

fn run(p: &VerifiedProgram, args: &[Value]) -> Vec<Value> {
    {
        let mut vm = Vm::new(NoHost, Limits::default());
        let unit = vm.install(p.clone()).unwrap();
        vm.run(FuncRef::new(unit, FuncId(0)), args, TraceMask::NONE, None)
    }
    .unwrap()
}

#[test]
fn unit_cycles_need_no_copies_or_scratch_alongside_scalar_cycles() {
    let mut body = Asm::new();
    body.set_register_types(vec![
        ValueType::Unit,
        ValueType::Unit,
        ValueType::Unit,
        ValueType::I64,
        ValueType::I64,
    ]);
    let join = body.block(&[Reg(1), Reg(2), Reg(3), Reg(4)]);
    body.jmp(join.with_args(&[Reg(2), Reg(1), Reg(4), Reg(3)]));
    body.place(join).unwrap();
    body.ret(Reg::EFFECT, &[Reg(1), Reg(2), Reg(3), Reg(4)]);
    let types = [
        ValueType::Unit,
        ValueType::Unit,
        ValueType::I64,
        ValueType::I64,
    ];
    let program = verify(body, &types, &types);
    assert_eq!(
        run(
            &program,
            &[Value::Unit, Value::Unit, Value::I64(7), Value::I64(9)]
        ),
        [Value::Unit, Value::Unit, Value::I64(9), Value::I64(7)]
    );
    let executable = program.verified(FuncId(0)).unwrap();
    assert_eq!(executable.reg_layout.counts.unit, 3);
    assert_eq!(executable.reg_layout.counts.i64s, 3);
    let ExecInstr::Jmp { copies, .. } = executable.instrs[0].instr else {
        panic!("jump")
    };
    assert_eq!(copies.len, 6); // Save to scratch, then swap, with no Unit transfers.
    assert!(
        executable
            .vregs(copies)
            .iter()
            .all(|reg| !matches!(reg, VReg::Unit))
    );
}

#[test]
fn parallel_edges_execute_every_three_register_cycle_and_fanout() {
    // All 27 assignments, including self edges, swaps, three-cycles, and fan-out. The source
    // registers are also parameter destinations, so sequential implementations give wrong values.
    for a in 1..=3 {
        for b in 1..=3 {
            for c in 1..=3 {
                let mut asm = Asm::new();
                asm.set_register_types(vec![
                    ValueType::Unit,
                    ValueType::I64,
                    ValueType::I64,
                    ValueType::I64,
                ]);
                let join = asm.block(&[Reg(1), Reg(2), Reg(3)]);
                asm.jmp(join.with_args(&[Reg(a), Reg(b), Reg(c)]));
                asm.place(join).unwrap();
                asm.ret(Reg::EFFECT, &[Reg(1), Reg(2), Reg(3)]);
                let p = verify(asm, &[ValueType::I64; 3], &[ValueType::I64; 3]);
                let values = [Value::I64(11), Value::I64(22), Value::I64(33)];
                assert_eq!(
                    run(&p, &values),
                    [
                        values[a as usize - 1].clone(),
                        values[b as usize - 1].clone(),
                        values[c as usize - 1].clone()
                    ]
                );
                assert_eq!(p.verified(FuncId(0)).unwrap().instrs.len(), 2);
            }
        }
    }
}

#[test]
fn equal_target_arms_keep_distinct_arguments_and_loop_backedges_work() {
    let mut asm = Asm::new();
    asm.set_register_types(vec![
        ValueType::Unit,
        ValueType::Bool,
        ValueType::I64,
        ValueType::I64,
    ]);
    let join = asm.block(&[Reg(2), Reg(3)]);
    asm.br(
        Reg(1),
        join.with_args(&[Reg(2), Reg(3)]),
        join.with_args(&[Reg(3), Reg(2)]),
    );
    asm.place(join).unwrap();
    asm.ret(Reg::EFFECT, &[Reg(2), Reg(3)]);
    let p = verify(
        asm,
        &[ValueType::Bool, ValueType::I64, ValueType::I64],
        &[ValueType::I64; 2],
    );
    for cond in [false, true] {
        assert_eq!(
            run(&p, &[Value::Bool(cond), Value::I64(7), Value::I64(9)]),
            if cond {
                vec![Value::I64(7), Value::I64(9)]
            } else {
                vec![Value::I64(9), Value::I64(7)]
            }
        );
    }
    let mut asm = Asm::new();
    asm.set_register_types(vec![
        ValueType::Unit,
        ValueType::I64,
        ValueType::I64,
        ValueType::I64,
        ValueType::I64,
        ValueType::I64,
        ValueType::Bool,
        ValueType::I64,
        ValueType::I64,
    ]);
    let head = asm.block(&[Reg(2), Reg(3)]);
    let body = asm.label();
    let done = asm.block(&[Reg(8)]);
    asm.const_i64(Reg(4), 0)
        .const_i64(Reg(5), 1)
        .jmp(head.with_args(&[Reg(1), Reg(4)]));
    asm.place(head).unwrap();
    asm.i64_gt(Reg(6), Reg(2), Reg(4))
        .br(Reg(6), body, done.with_args(&[Reg(3)]));
    asm.place(body).unwrap();
    asm.i64_add(Reg(7), Reg(3), Reg(2))
        .i64_sub(Reg(2), Reg(2), Reg(5))
        .jmp(head.with_args(&[Reg(2), Reg(7)]));
    asm.place(done).unwrap();
    asm.ret(Reg::EFFECT, &[Reg(8)]);
    let p = verify(asm, &[ValueType::I64], &[ValueType::I64]);
    for n in 0..100 {
        assert_eq!(run(&p, &[Value::I64(n)]), [Value::I64(n * (n + 1) / 2)]);
    }
}

#[test]
fn all_scalar_and_borrowed_payload_classes_transfer_without_changing_bits() {
    use crate::program::HostTypeId;
    use crate::value::ObjHandle;
    let types = [
        ValueType::Unit,
        ValueType::Bool,
        ValueType::I64,
        ValueType::U64,
        ValueType::F64,
        ValueType::Decimal,
        ValueType::Bytes,
        ValueType::Str,
        ValueType::Obj(HostTypeId(42)),
        ValueType::Func,
    ];
    let mut asm = Asm::new();
    asm.set_register_types(vec![
        ValueType::Unit,
        ValueType::Unit,
        ValueType::Unit,
        ValueType::Bool,
        ValueType::Bool,
        ValueType::I64,
        ValueType::I64,
        ValueType::U64,
        ValueType::U64,
        ValueType::F64,
        ValueType::F64,
        ValueType::Decimal,
        ValueType::Decimal,
        ValueType::Bytes,
        ValueType::Bytes,
        ValueType::Str,
        ValueType::Str,
        ValueType::Obj(HostTypeId(42)),
        ValueType::Obj(HostTypeId(42)),
        ValueType::Func,
        ValueType::Func,
    ]);
    // One swap cycle in each bank, with mixed classes interleaved in the declaration.
    let args: Vec<_> = types.iter().flat_map(|&ty| [ty, ty]).collect();
    let params: Vec<_> = args
        .iter()
        .enumerate()
        .map(|(i, _)| Reg(u32::try_from(i).unwrap() + 1))
        .collect();
    let join = asm.block(&params);
    let sources: Vec<_> = (1..=u32::try_from(args.len()).unwrap())
        .map(|r| Reg(if r % 2 == 1 { r + 1 } else { r - 1 }))
        .collect();
    asm.jmp(join.with_args(&sources));
    asm.place(join).unwrap();
    let rets: Vec<_> = (1..=u32::try_from(args.len()).unwrap()).map(Reg).collect();
    asm.ret(Reg::EFFECT, &rets);
    let p = verify(asm, &args, &args);
    let pairs = [
        [Value::Unit, Value::Unit],
        [Value::Bool(false), Value::Bool(true)],
        [Value::I64(i64::MIN), Value::I64(i64::MAX)],
        [Value::U64(0), Value::U64(u64::MAX)],
        [
            Value::F64(f64::from_bits(0x7ff8000000001234)),
            Value::F64(-0.0),
        ],
        [
            Value::Decimal(Decimal::new(123, 2)),
            Value::Decimal(Decimal::new(-123, 3)),
        ],
        [Value::Bytes(vec![0, 255]), Value::Bytes(vec![1, 2, 3])],
        [Value::Str("héllo".into()), Value::Str("世界".into())],
        [
            Value::Obj(crate::value::Obj {
                handle: ObjHandle(7),
                host_type: HostTypeId(42),
            }),
            Value::Obj(crate::value::Obj {
                handle: ObjHandle(9),
                host_type: HostTypeId(42),
            }),
        ],
        [
            Value::Func(FuncRef::new(UnitId(0), FuncId(0))),
            Value::Func(FuncRef::new(UnitId(0), FuncId(0))),
        ],
    ];
    let values: Vec<_> = pairs.into_iter().flatten().collect();
    let out = run(&p, &values);
    for (ix, (actual, expected)) in out
        .iter()
        .zip(sources.iter().map(|&r| &values[r.0 as usize - 1]))
        .enumerate()
    {
        if let (Value::F64(a), Value::F64(b)) = (actual, expected) {
            assert_eq!(a.to_bits(), b.to_bits());
        } else {
            assert_eq!(actual, expected, "slot {ix}");
        }
    }
    let counts = p.verified(FuncId(0)).unwrap().reg_layout.counts;
    assert_eq!(counts.i64s, 3);
    assert_eq!(counts.bytes, 3);
    assert_eq!(counts.strs, 3);
}

#[test]
fn aggregate_and_closure_handles_survive_parallel_cycles_and_run_cleanup() {
    let mut asm = Asm::new();
    asm.set_register_types(vec![
        ValueType::Unit,
        ValueType::I64,
        ValueType::Agg,
        ValueType::Agg,
        ValueType::Func,
        ValueType::Closure,
        ValueType::Closure,
    ]);
    let join = asm.block(&[Reg(2), Reg(3), Reg(5), Reg(6)]);
    asm.const_i64(Reg(1), 7)
        .tuple_new(Reg(2), &[Reg(1)])
        .tuple_new(Reg(3), &[])
        .const_func(Reg(4), FuncId(1));
    asm.closure_new(Reg(5), Reg(4), Reg(2))
        .closure_new(Reg(6), Reg(4), Reg(3))
        .jmp(join.with_args(&[Reg(3), Reg(2), Reg(6), Reg(5)]));
    asm.place(join).unwrap();
    asm.ret(Reg::EFFECT, &[Reg(2), Reg(3), Reg(5), Reg(6)]);
    let mut builder = ProgramBuilder::new();
    builder
        .push_function_checked(
            asm,
            FunctionSig {
                arg_types: vec![],
                ret_types: vec![
                    ValueType::Agg,
                    ValueType::Agg,
                    ValueType::Closure,
                    ValueType::Closure,
                ],
            },
        )
        .unwrap();
    let mut closure_body = Asm::new();
    closure_body.set_register_types(vec![ValueType::Unit, ValueType::Agg]);
    closure_body.ret(Reg::EFFECT, &[]);
    builder
        .push_function_checked(
            closure_body,
            FunctionSig {
                arg_types: vec![ValueType::Agg],
                ret_types: vec![],
            },
        )
        .unwrap();
    let p = builder.build_verified().unwrap();
    let mut vm = Vm::new(NoHost, Limits::default());
    let unit = vm.install(p.clone()).unwrap();
    let out = vm
        .run(FuncRef::new(unit, FuncId(0)), &[], TraceMask::NONE, None)
        .unwrap();
    let [
        Value::Agg(empty),
        Value::Agg(full),
        Value::Closure(a),
        Value::Closure(b),
    ] = &out[..]
    else {
        panic!("wrong outputs")
    };
    assert_eq!(a.env, *empty);
    assert_eq!(b.env, *full);
    assert_eq!(vm.aggregates().tuple_get(*full, 0).unwrap(), Value::I64(7));
    assert!(vm.aggregates().tuple_get(*empty, 0).is_err());
}

#[test]
fn matching_shapes_propagate_but_conflicting_or_opaque_edges_cannot_invent_them() {
    for mode in 0..3 {
        let mut asm = Asm::new();
        asm.set_register_types(vec![
            ValueType::Unit,
            ValueType::Bool,
            ValueType::I64,
            ValueType::Agg,
            ValueType::Agg,
            ValueType::Agg,
            ValueType::Agg,
            ValueType::I64,
        ]);
        let join = asm.block(&[Reg(5)]);
        asm.const_i64(Reg(2), 17).tuple_new(Reg(3), &[Reg(2)]);
        if mode == 0 {
            asm.tuple_new(Reg(4), &[Reg(2)]);
        } else if mode == 1 {
            asm.tuple_new(Reg(4), &[]);
        } else {
            asm.mov(Reg(4), Reg(6));
        }
        asm.tuple_new(Reg(5), &[Reg(2)]);
        asm.br(Reg(1), join.with_args(&[Reg(3)]), join.with_args(&[Reg(4)]));
        asm.place(join).unwrap();
        let use_pc = asm.pc();
        asm.tuple_get(Reg(7), Reg(5), 0);
        asm.ret(Reg::EFFECT, &[Reg(7)]);
        let p = program(
            asm,
            &[
                ValueType::Bool,
                ValueType::I64,
                ValueType::Agg,
                ValueType::Agg,
                ValueType::Agg,
                ValueType::Agg,
            ],
            &[ValueType::I64],
        );
        let result = verify_owned(p, &VerifyConfig::default());
        if mode == 0 {
            assert!(result.is_ok(), "{result:?}");
        } else {
            assert_eq!(
                result.unwrap_err(),
                VerifyError::UnknownAggregateShape {
                    func: FuncId(0),
                    pc: use_pc,
                    reg: Reg(5)
                }
            );
        }
    }
    // Copying a source fact into a parameter must leave the source fact usable too.
    let mut asm = Asm::new();
    asm.set_register_types(vec![
        ValueType::Unit,
        ValueType::I64,
        ValueType::Agg,
        ValueType::Agg,
        ValueType::I64,
        ValueType::I64,
    ]);
    let join = asm.block(&[Reg(3)]);
    asm.const_i64(Reg(1), 11)
        .tuple_new(Reg(2), &[Reg(1)])
        .jmp(join.with_args(&[Reg(2)]));
    asm.place(join).unwrap();
    asm.tuple_get(Reg(4), Reg(2), 0)
        .tuple_get(Reg(5), Reg(3), 0)
        .ret(Reg::EFFECT, &[Reg(4), Reg(5)]);
    assert_eq!(
        run(&verify(asm, &[], &[ValueType::I64; 2]), &[]),
        [Value::I64(11), Value::I64(11)]
    );
}

#[test]
fn edge_errors_identify_the_source_arm_target_and_argument() {
    for cond in [false, true] {
        let mut asm = Asm::new();
        asm.set_register_types(vec![
            ValueType::Unit,
            ValueType::Bool,
            ValueType::I64,
            ValueType::Bool,
            ValueType::I64,
        ]);
        let join = asm.block(&[Reg(4)]);
        asm.const_bool(Reg(1), cond)
            .const_i64(Reg(2), 7)
            .const_bool(Reg(3), true);
        let pc = asm.pc();
        asm.br(Reg(1), join.with_args(&[Reg(2)]), join.with_args(&[Reg(3)]));
        let target = asm.pc();
        asm.place(join).unwrap();
        asm.ret(Reg::EFFECT, &[Reg(4)]);
        assert_eq!(
            verify_owned(
                program(asm, &[], &[ValueType::I64]),
                &VerifyConfig::default()
            )
            .unwrap_err(),
            VerifyError::BlockEdge {
                func: FuncId(0),
                pc,
                arm: 1,
                target,
                error: BlockEdgeError::Type {
                    index: 0,
                    reg: Reg(3),
                    expected: ValueType::I64,
                    actual: Some(ValueType::Bool)
                }
            }
        );
    }
    let mut asm = Asm::new();
    asm.set_register_types(vec![ValueType::Unit, ValueType::I64]);
    let join = asm.block(&[Reg(1)]);
    asm.jmp(join);
    let target = asm.pc();
    asm.place(join).unwrap();
    asm.ret(Reg::EFFECT, &[Reg(1)]);
    assert_eq!(
        verify_owned(
            program(asm, &[], &[ValueType::I64]),
            &VerifyConfig::default()
        )
        .unwrap_err(),
        VerifyError::BlockEdge {
            func: FuncId(0),
            pc: Pc(0),
            arm: 0,
            target,
            error: BlockEdgeError::Arity {
                expected: 1,
                actual: 0
            }
        }
    );
}

#[test]
fn declarations_reject_invalid_parameters_and_bypassed_headers() {
    for params in [vec![Reg::EFFECT], vec![Reg(1), Reg(1)]] {
        let mut asm = Asm::new();
        asm.set_register_types(vec![ValueType::Unit, ValueType::I64]);
        let join = asm.block(&params);
        asm.jmp(join.with_args(&[Reg(1), Reg(1)][..params.len()]));
        let pc = asm.pc();
        asm.place(join).unwrap();
        asm.ret(Reg::EFFECT, &[]);
        assert!(
            matches!(verify_owned(program(asm,&[ValueType::I64],&[]),&VerifyConfig::default()),Err(VerifyError::BlockDeclaration{pc:p,..}) if p==pc)
        );
    }
    let mut asm = Asm::new();
    asm.set_register_types(vec![ValueType::Unit, ValueType::I64]);
    let entry = asm.block(&[Reg(1)]);
    asm.place(entry).unwrap();
    asm.ret(Reg::EFFECT, &[]);
    assert!(matches!(
        verify_owned(program(asm, &[], &[]), &VerifyConfig::default()),
        Err(VerifyError::BlockDeclaration {
            error: BlockDeclarationError::EntryParameters,
            ..
        })
    ));
    let mut asm = Asm::new();
    asm.set_register_types(vec![ValueType::Unit, ValueType::I64, ValueType::I64]);
    let join = asm.block(&[Reg(2)]);
    let interior = asm.label();
    asm.jmp(interior);
    let header = asm.pc();
    asm.place(join).unwrap();
    let target = asm.pc();
    asm.place(interior).unwrap();
    asm.ret(Reg::EFFECT, &[Reg(2)]);
    assert_eq!(
        verify_owned(
            program(asm, &[ValueType::I64], &[ValueType::I64]),
            &VerifyConfig::default()
        )
        .unwrap_err(),
        VerifyError::BlockEdge {
            func: FuncId(0),
            pc: Pc(0),
            arm: 0,
            target,
            error: BlockEdgeError::BypassesHeader { header }
        }
    );
    let mut asm = Asm::new();
    asm.set_register_types(vec![ValueType::Unit, ValueType::I64, ValueType::I64]);
    let join = asm.block(&[Reg(2)]);
    asm.const_i64(Reg(1), 7);
    asm.place(join).unwrap();
    asm.ret(Reg::EFFECT, &[Reg(2)]);
    assert!(matches!(
        verify_owned(
            program(asm, &[], &[ValueType::I64]),
            &VerifyConfig::default()
        ),
        Err(VerifyError::MissingTerminator { .. })
    ));
}

#[test]
fn source_headers_lexical_ends_successors_spans_and_fuel_stay_distinct() {
    #[derive(Default)]
    struct Events {
        attempts: Vec<(Pc, Pc, Option<u64>, u16)>,
        ends: Vec<(Pc, Option<Pc>)>,
    }
    impl TraceSink for Events {
        fn instr(
            &mut self,
            _: &Program,
            location: TraceLocation,
            end: Pc,
            span: Option<SpanId>,
            opcode: u16,
        ) {
            let (_, pc) = (location.func, location.pc);
            self.attempts.push((pc, end, span.map(SpanId::get), opcode));
        }
        fn instr_end(
            &mut self,
            _: &Program,
            location: TraceLocation,
            next: Option<TraceLocation>,
            outcome: TraceOutcome<'_>,
        ) {
            assert!(matches!(outcome, TraceOutcome::Ok));
            self.ends.push((location.pc, next.map(|l| l.pc)));
        }
    }
    let mut asm = Asm::new();
    asm.set_register_types(vec![ValueType::Unit, ValueType::I64, ValueType::I64]);
    let entry = asm.block(&[]);
    let join = asm.block(&[Reg(1), Reg(2)]);
    asm.place(entry).unwrap();
    let branch = asm.pc();
    asm.span(SpanId::new(11))
        .jmp(join.with_args(&[Reg(2), Reg(1)]));
    let header = asm.pc();
    asm.span(SpanId::new(22)).place(join).unwrap();
    let body = asm.pc();
    asm.ret(Reg::EFFECT, &[Reg(1), Reg(2)]);
    let p = verify(asm, &[ValueType::I64; 2], &[ValueType::I64; 2]);
    let source = crate::disasm::disassemble_function(p.program(), FuncId(0)).unwrap();
    assert_eq!(source.executable_pc(Pc(0)), Some(branch));
    assert_eq!(source.executable_pc(header), Some(body));
    let prepared = p.function(FuncId(0)).unwrap();
    let locations: Vec<_> = prepared.instructions().collect();
    assert_eq!(locations.len(), 2);
    assert_eq!(
        (locations[0].pc, locations[0].next_pc, locations[0].opcode),
        (branch, header, Opcode::JmpArgs)
    );
    assert_eq!(locations[1].pc, body);
    assert_eq!(prepared.register_slots(ValueType::I64), 3);
    assert_eq!(prepared.stats().operand_count, 8);

    let edge = source
        .instrs()
        .find(|iv| iv.pc() == branch)
        .unwrap()
        .edge(0)
        .unwrap();
    assert_eq!(edge.target, header);
    assert_eq!(edge.args.iter().collect::<Vec<_>>(), [Reg(2), Reg(1)]);
    for fuel in 0..=2 {
        let mut vm = Vm::new(
            NoHost,
            Limits {
                fuel,
                ..Limits::default()
            },
        );
        let mut events = Events::default();
        let mut outputs = vec![Value::I64(99)];
        let unit = vm.install(p.clone()).unwrap();
        let result = vm.run_into(
            FuncRef::new(unit, FuncId(0)),
            &[Value::I64(7), Value::I64(9)],
            &mut outputs,
            TraceMask::INSTR,
            Some(&mut events),
            None,
        );
        assert_eq!(events.attempts.len(), usize::try_from(fuel).unwrap());
        if fuel < 2 {
            let trap = result.unwrap_err();
            assert!(matches!(trap.trap, Trap::FuelExceeded));
            assert_eq!(trap.pc, if fuel == 0 { branch } else { body });
            assert_eq!(outputs, [Value::I64(99)]);
        } else {
            result.unwrap();
            assert_eq!(outputs, [Value::I64(99), Value::I64(9), Value::I64(7)]);
        }
        if fuel > 0 {
            assert_eq!(
                events.attempts[0],
                (branch, header, Some(11), Opcode::JmpArgs.code())
            );
            assert_eq!(events.ends[0], (branch, Some(body)));
        }
        if fuel == 2 {
            assert_eq!(events.attempts[1].2, Some(22));
        }
    }
}

#[test]
fn wide_reverse_chains_and_many_cycles_prepare_and_execute() {
    const WIDTH: u32 = 4096;
    for cycle in [false, true] {
        let types = vec![ValueType::I64; WIDTH as usize + 1];
        let mut params: Vec<_> = (1..=WIDTH).map(Reg).collect();
        let mut sources: Vec<_> = (1..=WIDTH)
            .map(|reg| {
                Reg(if cycle {
                    if reg % 2 == 1 { reg + 1 } else { reg - 1 }
                } else {
                    reg + 1
                })
            })
            .collect();
        let expected = sources.clone();
        params.reverse();
        sources.reverse();
        let mut asm = Asm::new();
        let mut register_types = vec![ValueType::I64; 4098];
        register_types[0] = ValueType::Unit;
        asm.set_register_types(register_types);
        let join = asm.block(&params);
        asm.jmp(join.with_args(&sources));
        asm.place(join).unwrap();
        let returns: Vec<_> = (1..=WIDTH).map(Reg).collect();
        asm.ret(Reg::EFFECT, &returns);
        let p = verify(asm, &types, &types[..WIDTH as usize]);
        let values: Vec<_> = (1..=WIDTH + 1)
            .map(|value| Value::I64(i64::from(value)))
            .collect();
        assert_eq!(
            run(&p, &values),
            expected
                .iter()
                .map(|&value| Value::I64(i64::from(value.0)))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            p.verified(FuncId(0)).unwrap().reg_layout.counts.i64s,
            WIDTH as usize + 1 + usize::from(cycle)
        );
    }
}

#[test]
fn malformed_headers_lists_and_splits_fail_without_panics() {
    use crate::codec::{Operand, decode_instruction, encode_instruction};
    let mut header = Vec::new();
    encode_instruction(Opcode::Block, &[Operand::RegList(&[Reg(1)])], &mut header).unwrap();
    assert!(decode_instruction(&header).is_ok());
    for end in 0..header.len() {
        assert!(decode_instruction(&header[..end]).is_err());
    }
    assert!(decode_instruction(&[Opcode::Block as u8, 0xff, 0xff, 0xff, 0xff, 0x0f]).is_err());
    assert!(decode_instruction(&[Opcode::Block as u8, 1]).is_err());
    for split in [0, 1] {
        let mut p = program(
            {
                let mut asm = Asm::new();
                asm.set_register_types(vec![ValueType::Unit, ValueType::Bool]);
                asm.ret(Reg::EFFECT, &[]);
                asm
            },
            &[ValueType::Bool],
            &[],
        );
        let mut bytes = Vec::new();
        // Self target, no headers: valid empty arm is a loop, invalid split must be rejected
        // even when there is no declaration in this function.
        encode_instruction(
            Opcode::BrArgs,
            &[
                Operand::Reg(Reg(1)),
                Operand::Pc(Pc(0)),
                Operand::Pc(Pc(0)),
                Operand::ImmU32(split),
                Operand::RegList(&[]),
            ],
            &mut bytes,
        )
        .unwrap();
        p.functions[0].bytecode.offset = 0;
        p.functions[0].bytecode.len = u32::try_from(bytes.len()).unwrap();
        p.bytecode_data = bytes;
        let result = verify_owned(p, &VerifyConfig::default());
        if split == 0 {
            assert!(result.is_ok());
        } else {
            assert!(matches!(
                result,
                Err(VerifyError::BlockEdge {
                    error: BlockEdgeError::InvalidArgumentSplit,
                    ..
                })
            ));
        }
    }
}

#[test]
fn calls_into_entry_declarations_keep_scope_locations_and_spans_together() {
    use crate::trace::ScopeKind;
    #[derive(Default)]
    struct Scopes(Vec<(FuncId, Pc, Option<u64>)>);
    impl TraceSink for Scopes {
        fn scope_enter(
            &mut self,
            _: &Program,
            kind: ScopeKind,
            _: usize,
            location: TraceLocation,
            span: Option<SpanId>,
        ) {
            let (func, pc) = (location.func, location.pc);
            if matches!(kind, ScopeKind::CallFrame { .. }) {
                self.0.push((func, pc, span.map(SpanId::get)));
            }
        }
    }
    for indirect in [false, true] {
        let mut builder = ProgramBuilder::new();
        let mut body = Asm::new();
        body.set_register_types(vec![ValueType::Unit, ValueType::I64]);
        let entry = body.block(&[]);
        body.span(SpanId::new(11)).place(entry).unwrap();
        let body_pc = body.pc();
        body.span(SpanId::new(22)).ret(Reg::EFFECT, &[Reg(1)]);
        let callee = builder
            .push_function_checked(
                body,
                FunctionSig {
                    arg_types: vec![ValueType::I64],
                    ret_types: vec![ValueType::I64],
                },
            )
            .unwrap();
        let mut caller = Asm::new();
        caller.set_register_types(vec![
            ValueType::Unit,
            ValueType::I64,
            ValueType::Func,
            ValueType::I64,
        ]);
        if indirect {
            let sig = builder
                .call_sig(FunctionSig {
                    arg_types: vec![ValueType::I64],
                    ret_types: vec![ValueType::I64],
                })
                .unwrap();
            caller.const_func(Reg(2), callee).call_indirect(
                Reg::EFFECT,
                sig,
                Reg(2),
                Reg::EFFECT,
                &[Reg(1)],
                &[Reg(3)],
            );
        } else {
            caller.call(Reg::EFFECT, callee, Reg::EFFECT, &[Reg(1)], &[Reg(3)]);
        }
        caller.ret(Reg::EFFECT, &[Reg(3)]);
        let entry = builder
            .push_function_checked(
                caller,
                FunctionSig {
                    arg_types: vec![ValueType::I64],
                    ret_types: vec![ValueType::I64],
                },
            )
            .unwrap();
        let p = builder.build_verified().unwrap();
        let mut scopes = Scopes::default();
        let out = {
            let mut vm = Vm::new(NoHost, Limits::default());
            let unit = vm.install(p.clone()).unwrap();
            vm.run(
                FuncRef::new(unit, entry),
                &[Value::I64(7)],
                TraceMask::CALL,
                Some(&mut scopes),
            )
        }
        .unwrap();
        assert_eq!(out, [Value::I64(7)]);
        assert_eq!(
            scopes.0,
            [(entry, Pc(0), None), (callee, body_pc, Some(22))]
        );
    }
}

#[test]
fn aggregate_shape_cycles_read_the_original_predecessor_facts() {
    let mut asm = Asm::new();
    asm.set_register_types(vec![
        ValueType::Unit,
        ValueType::I64,
        ValueType::Agg,
        ValueType::Agg,
        ValueType::Bool,
        ValueType::Bool,
        ValueType::I64,
    ]);
    let join = asm.block(&[Reg(2), Reg(3)]);
    asm.const_i64(Reg(1), 17)
        .tuple_new(Reg(2), &[Reg(1)])
        .const_bool(Reg(4), true)
        .tuple_new(Reg(3), &[Reg(4)])
        .jmp(join.with_args(&[Reg(3), Reg(2)]));
    asm.place(join).unwrap();
    asm.tuple_get(Reg(5), Reg(2), 0)
        .tuple_get(Reg(6), Reg(3), 0)
        .ret(Reg::EFFECT, &[Reg(5), Reg(6)]);
    assert_eq!(
        run(&verify(asm, &[], &[ValueType::Bool, ValueType::I64]), &[]),
        [Value::Bool(true), Value::I64(17)]
    );
}

#[test]
fn uninitialized_edge_arguments_report_the_offending_arm_and_slot() {
    let mut asm = Asm::new();
    asm.set_register_types(vec![ValueType::Unit, ValueType::Bool, ValueType::I64]);
    let join = asm.block(&[Reg(2)]);
    asm.const_bool(Reg(1), true);
    let pc = asm.pc();
    asm.br(Reg(1), join.with_args(&[Reg(2)]), join.with_args(&[Reg(2)]));
    let target = asm.pc();
    asm.place(join).unwrap();
    asm.ret(Reg::EFFECT, &[Reg(2)]);
    assert_eq!(
        verify_owned(
            program(asm, &[], &[ValueType::I64]),
            &VerifyConfig::default()
        )
        .unwrap_err(),
        VerifyError::BlockEdge {
            func: FuncId(0),
            pc,
            arm: 0,
            target,
            error: BlockEdgeError::Type {
                index: 0,
                reg: Reg(2),
                expected: ValueType::I64,
                actual: None
            }
        }
    );
}

#[test]
fn table_dispatch_preserves_arms_and_defaults_without_truncating_indices() {
    use ValueType::*;
    for (ty, first, last, miss) in [
        (I32, Value::I32(0), Value::I32(2), Value::I32(-1)),
        (U32, Value::U32(0), Value::U32(2), Value::U32(3)),
        (I64, Value::I64(0), Value::I64(2), Value::I64(i64::MIN)),
        (U64, Value::U64(0), Value::U64(2), Value::U64(1 << 32)),
    ] {
        let mut asm = Asm::new();
        asm.set_register_types(vec![Unit, ty, I64]);
        let (a, b, fallback) = (asm.label(), asm.label(), asm.label());
        asm.br_table(Reg(1), &[a, a, b], fallback);
        for (label, n) in [(a, 10), (b, 20), (fallback, 30)] {
            asm.place(label).unwrap();
            asm.const_i64(Reg(2), n).ret(Reg::EFFECT, &[Reg(2)]);
        }
        let p = verify(asm, &[ty], &[I64]);
        let source = crate::disasm::disassemble_function(p.program(), FuncId(0)).unwrap();
        let table = source.instrs().next().unwrap();
        assert_eq!(table.edge(0).unwrap().target, table.edge(1).unwrap().target);
        assert_ne!(table.edge(2).unwrap().target, table.edge(3).unwrap().target);
        assert!(table.edge(4).is_none());
        for (index, expected) in [(first, 10), (last, 20), (miss, 30)] {
            assert_eq!(run(&p, &[index]), [Value::I64(expected)]);
        }
    }
}

#[test]
fn table_requires_integer_index_and_checks_every_arm_even_the_default() {
    for ty in [ValueType::Bool, ValueType::I64] {
        let mut asm = Asm::new();
        asm.set_register_types(vec![ValueType::Unit, ty]);
        let done = asm.label();
        asm.br_table(Reg(1), &[], done);
        asm.place(done).unwrap();
        asm.ret(Reg::EFFECT, &[]);
        let p = verify_owned(program(asm, &[ty], &[]), &VerifyConfig::default());
        if ty == ValueType::Bool {
            assert!(matches!(p, Err(VerifyError::IntegerIndexRequired { .. })));
        } else {
            assert!(run(&p.unwrap(), &[Value::I64(0)]).is_empty());
        }
    }
    let mut asm = Asm::new();
    asm.set_register_types(vec![ValueType::Unit, ValueType::U32]);
    let done = asm.label();
    let needs_arg = asm.block(&[Reg(1)]);
    asm.br_table(Reg(1), &[done, done, done], needs_arg);
    asm.place(done).unwrap();
    asm.ret(Reg::EFFECT, &[]);
    asm.place(needs_arg).unwrap();
    asm.ret(Reg::EFFECT, &[]);
    let result = verify_owned(
        program(asm, &[ValueType::U32], &[]),
        &VerifyConfig::default(),
    );
    assert!(matches!(result, Err(VerifyError::BlockEdge { arm: 3, .. })));
}
