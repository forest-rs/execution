// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! A small runnable `execution_graph` example.
//!
//! Shows:
//! - Host calls recording dependency keys
//! - Incremental reruns after invalidating an input
//! - A best-effort “why re-ran” cause path per executed node

extern crate alloc;

use alloc::rc::Rc;
use alloc::sync::Arc;
use core::cell::RefCell;

use execution_graph::{
    ExecutionGraph, GraphError, ReportDetailMask, ResourceKey, RunDetailReport, TapeError,
    TapeExecutor,
};
use execution_tape::asm::{Asm, FunctionSig, ProgramBuilder, Reg};
use execution_tape::host::{
    Host, HostContext, HostError, HostSig, ResourceKeyRef, SigHash, ValueRef, sig_hash,
};
use execution_tape::program::ValueType;
use execution_tape::value::{FuncId, Value};
use execution_tape::verifier::VerifiedProgram;
use execution_tape::vm::Limits;

type TaxGraph = ExecutionGraph<TapeExecutor<TaxHost>>;

#[derive(Debug)]
struct TaxHost {
    rate_bp: Rc<RefCell<i64>>,
}

impl TaxHost {
    const TAX_RATE_KEY: u64 = 0;
}

impl Host for TaxHost {
    fn call(
        &mut self,
        symbol: &str,
        sig_hash: SigHash,
        _args: &[ValueRef<'_>],
        rets: &mut [Value],
        mut ctx: HostContext<'_, '_>,
    ) -> Result<u64, HostError> {
        match symbol {
            "tax_rate_bp" => {
                ctx.record_read(ResourceKeyRef::HostState {
                    op: sig_hash,
                    key: Self::TAX_RATE_KEY,
                });
                rets[0] = Value::I64(*self.rate_bp.borrow());
                Ok(0)
            }
            _ => Err(HostError::UnknownSymbol),
        }
    }
}

fn program_price_subtotal() -> (Arc<VerifiedProgram>, FuncId) {
    // fn price_subtotal(qty: i64, unit_price: i64) -> i64 { qty * unit_price }
    let mut pb = ProgramBuilder::new();
    pb.set_program_name("tax_price_subtotal_program");
    let mut a = Asm::new();
    let mut kinds = vec![ValueType::I64; 4];
    kinds[0] = ValueType::Unit;
    a.set_register_types(kinds);
    a.i64_mul(Reg(3), Reg(1), Reg(2));
    a.ret(Reg::EFFECT, &[Reg(3)]);

    let f = pb
        .push_function_checked(
            a,
            FunctionSig {
                arg_types: vec![ValueType::I64, ValueType::I64],
                ret_types: vec![ValueType::I64],
            },
        )
        .unwrap();
    pb.set_function_name(f, "price_subtotal").unwrap();
    pb.set_function_output_name(f, 0, "subtotal").unwrap();
    (Arc::new(pb.build_verified().unwrap()), f)
}

fn program_tax_amount() -> (Arc<VerifiedProgram>, FuncId) {
    // fn tax_amount(subtotal: i64) -> i64 { subtotal * host.tax_rate_bp() / 10000 }
    let mut pb = ProgramBuilder::new();
    pb.set_program_name("tax_amount_program");
    let sig = HostSig {
        args: vec![],
        rets: vec![ValueType::I64],
    };
    let host_sig = pb.host_sig_for("tax_rate_bp", sig.clone());

    let mut a = Asm::new();
    let mut kinds = vec![ValueType::I64; 6];
    kinds[0] = ValueType::Unit;
    a.set_register_types(kinds);
    a.host_call(Reg::EFFECT, host_sig, Reg::EFFECT, &[], &[Reg(2)]); // rate_bp in r2
    a.i64_mul(Reg(3), Reg(1), Reg(2)); // subtotal * rate
    a.const_i64(Reg(4), 10_000);
    a.i64_div(Reg(5), Reg(3), Reg(4));
    a.ret(Reg::EFFECT, &[Reg(5)]);

    let f = pb
        .push_function_checked(
            a,
            FunctionSig {
                arg_types: vec![ValueType::I64],
                ret_types: vec![ValueType::I64],
            },
        )
        .unwrap();
    pb.set_function_name(f, "tax_amount").unwrap();
    pb.set_function_output_name(f, 0, "tax").unwrap();
    (Arc::new(pb.build_verified().unwrap()), f)
}

fn program_total() -> (Arc<VerifiedProgram>, FuncId) {
    // fn total(subtotal: i64, tax: i64) -> i64 { subtotal + tax }
    let mut pb = ProgramBuilder::new();
    pb.set_program_name("tax_total_program");
    let mut a = Asm::new();
    let mut kinds = vec![ValueType::I64; 4];
    kinds[0] = ValueType::Unit;
    a.set_register_types(kinds);
    a.i64_add(Reg(3), Reg(1), Reg(2));
    a.ret(Reg::EFFECT, &[Reg(3)]);

    let f = pb
        .push_function_checked(
            a,
            FunctionSig {
                arg_types: vec![ValueType::I64, ValueType::I64],
                ret_types: vec![ValueType::I64],
            },
        )
        .unwrap();
    pb.set_function_name(f, "total").unwrap();
    pb.set_function_output_name(f, 0, "total").unwrap();
    (Arc::new(pb.build_verified().unwrap()), f)
}

fn fmt_key(g: &TaxGraph, key: &ResourceKey) -> String {
    match key {
        ResourceKey::InputId(id) => format!("InputId({id})"),
        ResourceKey::Input(name) => format!("Input({name})"),
        ResourceKey::NodeOutput { node, output } => {
            let label = g.node_label(*node).unwrap_or("<unknown>");
            let output = g.output_name(*node, *output).unwrap_or("<removed>");
            format!("NodeOutput({label}:{output})")
        }
        ResourceKey::HostState { op, key } => format!("HostState(op={}, key={key})", op.as_u64()),
        ResourceKey::ObjectField {
            host_type,
            handle,
            field,
        } => format!("ObjectField({host_type}, {handle}, {field})"),
        ResourceKey::OpaqueHost(op) => format!("OpaqueHost(op={})", op.as_u64()),
    }
}

fn print_report(g: &TaxGraph, report: RunDetailReport) {
    for r in report.executed {
        let label = r
            .node_label
            .as_deref()
            .or_else(|| g.node_label(r.node))
            .unwrap_or("<unknown>");
        let because_of = r
            .because_of
            .as_ref()
            .map(|k| fmt_key(g, k))
            .unwrap_or_else(|| "<none>".to_string());
        println!(
            "  - {label} (node={}): because this is dirty: {because_of}",
            r.node.as_u64()
        );
        let path_suffix = match r.why_path_traced {
            Some(false) => " (fallback)",
            _ => "",
        };
        println!("    path{path_suffix}:");
        for k in r.why_path.unwrap_or_default() {
            println!("      - {}", fmt_key(g, &k));
        }
    }
}

fn main() -> Result<(), GraphError<TapeError>> {
    let emit_dot = std::env::args().skip(1).any(|arg| arg == "--dot");

    let rate_bp: Rc<RefCell<i64>> = Rc::new(RefCell::new(825));
    let mut executor = TapeExecutor::new(
        TaxHost {
            rate_bp: rate_bp.clone(),
        },
        Limits::default(),
    );
    executor.set_strict_deps(true);
    let mut g = ExecutionGraph::new(executor);

    let (p_prog, p_entry) = program_price_subtotal();
    let (t_prog, t_entry) = program_tax_amount();
    let (sum_prog, sum_entry) = program_total();

    let n_price = g.add_tape_node(p_prog, p_entry, vec!["qty".into(), "unit_price".into()])?;
    let n_tax = g.add_tape_node(t_prog, t_entry, vec!["subtotal".into()])?;
    let n_total = g.add_tape_node(sum_prog, sum_entry, vec!["subtotal".into(), "tax".into()])?;
    g.set_node_label(n_price, "price_subtotal")?;
    g.set_node_label(n_tax, "tax_amount")?;
    g.set_node_label(n_total, "total")?;

    g.set_input_value(n_price, "qty", Value::I64(2).into())?;
    g.set_input_value(n_price, "unit_price", Value::I64(120).into())?;

    g.connect(n_price, "subtotal", n_tax, "subtotal")?;
    g.connect(n_price, "subtotal", n_total, "subtotal")?;
    g.connect(n_tax, "tax", n_total, "tax")?;

    if emit_dot {
        g.run_all()?;
        println!("{}", g.to_dot());
        return Ok(());
    }

    let _ = g.run_all_with_report(ReportDetailMask::FULL)?;
    let total0 = g
        .node_outputs(n_total)
        .and_then(|o| o.get("total"))
        .cloned();
    println!("🟩 total (first run): {total0:?}");

    // Change 1: the order quantity changes.
    println!();
    println!("🟦 change: qty");
    g.set_input_value(n_price, "qty", Value::I64(3).into())?;
    g.invalidate_input("qty");

    let report = g.run_all_with_report(ReportDetailMask::FULL)?;
    let total1 = g
        .node_outputs(n_total)
        .and_then(|o| o.get("total"))
        .cloned();
    println!("🟩 total (after qty change): {total1:?}");

    println!();
    println!("🟧 why re-ran after qty change (one plausible path per executed node):");
    println!("  🟫 note: this is not an exhaustive explanation; other causes may exist.");
    print_report(&g, report);

    // Change 2: the tax rate changes (host state). This should re-run only the nodes that depend
    // on that host state (tax_amount and total), not price_subtotal.
    println!();
    println!("🟦 change: tax rate (host state)");
    *rate_bp.borrow_mut() = 900;

    let tax_rate_sig = HostSig {
        args: vec![],
        rets: vec![ValueType::I64],
    };
    g.invalidate_tape_key(ResourceKeyRef::HostState {
        op: sig_hash(&tax_rate_sig),
        key: TaxHost::TAX_RATE_KEY,
    });

    let report = g.run_all_with_report(ReportDetailMask::FULL)?;
    let total2 = g
        .node_outputs(n_total)
        .and_then(|o| o.get("total"))
        .cloned();
    println!();
    println!("🟩 total (after tax rate change): {total2:?}");

    println!();
    println!("🟧 why re-ran after tax rate change (one plausible path per executed node):");
    println!("  🟫 note: this is not an exhaustive explanation; other causes may exist.");
    print_report(&g, report);

    Ok(())
}
