// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Bounded descriptions of recorded values and source operands, without guest-state inference.

use std::borrow::Cow;

use execution_tape::disasm::{CallTarget, ConstValue, InstrView, Operands, RegList};
use execution_tape::host::HostError;
use execution_tape::program::{HostSigId, Program, Reg, TagId, ValueType};
use execution_tape::recording::{AggregateId, RecordedValue, Recording};
use execution_tape::value::{AggType, FuncId, FuncRef, TagRef, UnitId};

#[derive(Debug)]
pub(super) struct VerificationDiagnostic {
    pub(super) summary: String,
    pub(super) path: Option<String>,
}

pub(super) fn verification(
    program: &Program,
    error: &execution_tape::verifier::VerifyError,
) -> VerificationDiagnostic {
    use execution_tape::contract::{Contract, ContractPath, ContractPosition};
    use execution_tape::verifier::VerifyError;
    let VerifyError::ContractMismatch {
        func,
        pc,
        position,
        error,
    } = error
    else {
        return VerificationDiagnostic {
            summary: diagnostic(error),
            path: None,
        };
    };
    let (subject, root, label, contract) = match *position {
        ContractPosition::Result { index } => (
            function(program, *func),
            format!("result[{index}]"),
            format!("Return value {}", u64::from(index) + 1),
            program
                .functions
                .get(func.0 as usize)
                .and_then(|function| function.ret_contracts(program).ok())
                .and_then(|ids| ids.get(index as usize))
                .copied(),
        ),
        ContractPosition::IndirectArgument { signature, index } => (
            format!("Indirect call #{}", signature.0),
            format!("argument[{index}]"),
            format!("Indirect argument {}", u64::from(index) + 1),
            program
                .call_sig(signature)
                .and_then(|entry| program.call_sig_arg_contracts(entry).ok())
                .and_then(|ids| ids.get(index as usize))
                .copied(),
        ),
        ContractPosition::LinkArgument { link, index } => {
            let name = program
                .link_name(link)
                .map_or_else(|| format!("#{}", link.0), String::from);
            (
                format!("Call through link {name}"),
                format!("argument[{index}]"),
                format!("Argument {} through link {name}", u64::from(index) + 1),
                program
                    .link(link)
                    .and_then(|entry| program.call_sig(entry.call_sig))
                    .and_then(|entry| program.call_sig_arg_contracts(entry).ok())
                    .and_then(|ids| ids.get(index as usize))
                    .copied(),
            )
        }
        ContractPosition::Payload { tag, index } => (
            format!("Throw of {}", exception_tag(program, tag)),
            format!("payload[{index}]"),
            format!(
                "Payload {} of {}",
                u64::from(index) + 1,
                exception_tag(program, tag)
            ),
            program
                .tag(tag)
                .and_then(|entry| program.tag_payload_contracts(entry).ok())
                .and_then(|ids| ids.get(index as usize))
                .copied(),
        ),
        ContractPosition::Resumption { tag, index } => (
            format!("Resumption of {}", exception_tag(program, tag)),
            format!("value[{index}]"),
            format!(
                "Resumption value {} of {}",
                u64::from(index) + 1,
                exception_tag(program, tag)
            ),
            program
                .tag(tag)
                .and_then(|entry| program.tag_result_contracts(entry).ok())
                .and_then(|ids| ids.get(index as usize))
                .copied(),
        ),
        ContractPosition::Argument { callee, index } => (
            format!("Call to {}", function(program, callee)),
            format!("argument[{index}]"),
            format!(
                "Argument {} to {}",
                u64::from(index) + 1,
                function(program, callee)
            ),
            program
                .functions
                .get(callee.0 as usize)
                .and_then(|function| function.arg_contracts(program).ok())
                .and_then(|ids| ids.get(index as usize))
                .copied(),
        ),
        other => {
            let position = other.to_string();
            (position.clone(), position.clone(), position, None)
        }
    };
    let mut indexed = root;
    let mut trail = label;
    let mut contract = contract.and_then(|id| program.contracts.get(id));
    for &step in error.path.iter().take(8) {
        let ContractPath::Member(index) = step else {
            indexed.push_str(".environment");
            trail.push_str(" → captured environment");
            contract = None;
            continue;
        };
        indexed.push_str(&format!("[{index}]"));
        let (member, child) = match contract {
            Some(Contract::Tuple(members)) => (
                format!("tuple element {}", index.saturating_add(1)),
                members.get(index).copied().flatten(),
            ),
            Some(Contract::Struct { type_id, fields }) => {
                let name = program
                    .types
                    .structs
                    .get(type_id.0 as usize)
                    .and_then(|schema| program.types.struct_field_name_ids(schema).ok())
                    .and_then(|names| names.get(index))
                    .and_then(|&id| program.types.field_name_str(id));
                (
                    name.map_or_else(
                        || format!("field {}", index.saturating_add(1)),
                        |name| format!("field {}", preview(name, 40)),
                    ),
                    fields.get(index).copied(),
                )
            }
            Some(Contract::Array { element, .. }) => (
                format!("array element {}", index.saturating_add(1)),
                Some(element),
            ),
            _ => (format!("member {}", index.saturating_add(1)), None),
        };
        trail.push_str(&format!(" → {member}"));
        contract = child.and_then(|id| program.contracts.get(id));
    }
    if error.path.len() > 8 {
        indexed.push_str("[…]");
        trail.push_str(&format!(" → … {} more members", error.path.len() - 8));
    }
    VerificationDiagnostic {
        summary: format!("{subject}: {} at {indexed} (byte {pc})", error.mismatch),
        path: Some(trail),
    }
}

pub(super) fn preview(text: &str, limit: usize) -> String {
    let mut output: String = text
        .chars()
        .take(limit)
        .flat_map(char::escape_debug)
        .collect();
    if text.chars().nth(limit).is_some() {
        output.push('…');
    }
    output
}

pub(super) fn function(program: &Program, id: FuncId) -> String {
    program
        .function_name(id)
        .map_or_else(|| format!("function #{}", id.0), |name| preview(name, 28))
}

pub(super) fn host(program: &Program, id: HostSigId) -> String {
    program
        .host_sig(id)
        .and_then(|entry| program.symbol_str(entry.symbol).ok())
        .map_or_else(|| format!("host #{}", id.0), |name| preview(name, 28))
}

/// The program a recorded unit runs, or the entry program for a unit the recording lacks.
pub(super) fn code(record: &Recording, unit: UnitId) -> &Program {
    record
        .unit(unit)
        .map_or_else(|| record.program().program(), |unit| unit.program.program())
}

/// A function of any recorded unit, prefixed by its unit when that is not the entry unit.
pub(super) fn function_ref(record: &Recording, func: FuncRef) -> String {
    let name = function(code(record, func.unit), func.func);
    match record.entry() {
        Some(entry) if entry.entry.unit != func.unit => format!("u{}:{name}", func.unit.0),
        _ => name,
    }
}

/// A VM tag of the recorded turn.
pub(super) fn vm_tag(record: &Recording, tag: TagRef) -> String {
    record
        .tag_name(tag)
        .map_or_else(|| format!("tag #{}", tag.0), |name| preview(name, 28))
}

pub(super) fn exception_tag(program: &Program, id: TagId) -> String {
    program
        .tag_name(id)
        .map_or_else(|| format!("tag #{}", id.0), |name| preview(name, 28))
}

pub(super) fn type_name(kind: ValueType) -> String {
    match kind {
        ValueType::Unit => "unit".into(),
        ValueType::Bool => "bool".into(),
        ValueType::I64 => "i64".into(),
        ValueType::U64 => "u64".into(),
        ValueType::F64 => "f64".into(),
        ValueType::I32 => "i32".into(),
        ValueType::U32 => "u32".into(),
        ValueType::F32 => "f32".into(),
        ValueType::Decimal => "decimal".into(),
        ValueType::Str => "text".into(),
        ValueType::Bytes => "bytes".into(),
        ValueType::Agg => "aggregate".into(),
        ValueType::Func => "function".into(),
        ValueType::Closure => "closure".into(),
        ValueType::Exn => "exception".into(),
        ValueType::Cont => "continuation".into(),
        ValueType::Obj(id) => format!("object #{}", id.0),
    }
}

pub(super) fn types<'a>(
    values: impl IntoIterator<Item = &'a ValueType, IntoIter: ExactSizeIterator>,
) -> String {
    let values = values.into_iter();
    let count = values.len();
    let mut output = values
        .take(4)
        .map(|&kind| type_name(kind))
        .collect::<Vec<_>>()
        .join(", ");
    if count > 4 {
        output.push_str(&format!(", … +{}", count - 4));
    }
    format!("({output})")
}

pub(super) fn contract(
    table: &execution_tape::contract::ContractTable,
    id: execution_tape::contract::ContractId,
) -> String {
    fn summary(
        table: &execution_tape::contract::ContractTable,
        id: execution_tape::contract::ContractId,
        depth: u8,
    ) -> String {
        use execution_tape::contract::Contract;
        let Some(contract) = table.get(id) else {
            return format!("<invalid contract #{}>", id.0);
        };
        if let Contract::Kind(kind) = contract {
            return type_name(kind);
        }
        if depth == 0 {
            return format!("{} #{}", type_name(contract.kind()), id.0);
        }
        let members = |ids: &[Option<execution_tape::contract::ContractId>]| {
            let mut text = ids
                .iter()
                .take(4)
                .map(|id| id.map_or_else(|| "?".into(), |id| summary(table, id, depth - 1)))
                .collect::<Vec<_>>()
                .join(", ");
            if ids.len() > 4 {
                text.push_str(&format!(", … +{}", ids.len() - 4));
            }
            text
        };
        match contract {
            Contract::Kind(_) => unreachable!(),
            Contract::Tuple(ids) => format!("tuple({})", members(ids)),
            Contract::Struct { type_id, fields } => {
                let hidden = fields.len().saturating_sub(4);
                let fields: Vec<_> = fields.iter().take(4).copied().map(Some).collect();
                let mut preview = members(&fields);
                if hidden > 0 {
                    preview.push_str(&format!(", … +{hidden}"));
                }
                format!("struct #{}({preview})", type_id.0)
            }
            Contract::Function { args, rets } | Contract::Closure { args, rets } => {
                let list = |values: &[execution_tape::contract::ContractId]| {
                    let mut text = values
                        .iter()
                        .take(4)
                        .map(|&id| summary(table, id, depth - 1))
                        .collect::<Vec<_>>()
                        .join(", ");
                    if values.len() > 4 {
                        text.push_str(&format!(", … +{}", values.len() - 4));
                    }
                    text
                };
                format!(
                    "{}({}) → ({})",
                    if matches!(contract, Contract::Function { .. }) {
                        "function"
                    } else {
                        "closure"
                    },
                    list(args),
                    list(rets)
                )
            }
            Contract::Array {
                elem_type_id,
                element,
            } => format!(
                "array #{}<{}>",
                elem_type_id.0,
                summary(table, element, depth - 1)
            ),
        }
    }
    summary(table, id, 2)
}

pub(super) fn contracts(program: &Program, ids: &[execution_tape::contract::ContractId]) -> String {
    let mut values = ids
        .iter()
        .take(4)
        .map(|&id| contract(&program.contracts, id))
        .collect::<Vec<_>>()
        .join(", ");
    if ids.len() > 4 {
        values.push_str(&format!(", … +{}", ids.len() - 4));
    }
    format!("({values})")
}

pub(super) fn signature(program: &Program, id: HostSigId) -> String {
    let Some(entry) = program.host_sig(id) else {
        return "signature unavailable".into();
    };
    format!(
        "{}{} → {}",
        host(program, id),
        program
            .host_sig_args(entry)
            .map(types)
            .unwrap_or_else(|_| "(<malformed argument types>)".into()),
        program
            .host_sig_rets(entry)
            .map(types)
            .unwrap_or_else(|_| "(<malformed return types>)".into())
    )
}

pub(super) fn host_error(error: &HostError) -> Cow<'static, str> {
    match error {
        HostError::UnknownSymbol => "unknown symbol".into(),
        HostError::SignatureMismatch => "signature mismatch".into(),
        HostError::ProgramMismatch => "program mismatch".into(),
        HostError::Failed => "host failed".into(),
        HostError::Custom(_) => "typed host failure (payload retained)".into(),
        HostError::Throw(_) => "raised a guest exception".into(),
        other => other.to_string().into(),
    }
}

pub(super) fn aggregate_kind(kind: AggType) -> &'static str {
    match kind {
        AggType::Tuple { .. } => "tuple",
        AggType::Struct { .. } => "struct",
        AggType::Array { .. } => "array",
    }
}

fn atom(record: &Recording, value: &RecordedValue, limit: usize) -> String {
    match value {
        RecordedValue::Unit => "()".into(),
        RecordedValue::Bool(value) => value.to_string(),
        RecordedValue::I64(value) => value.to_string(),
        RecordedValue::U64(value) => value.to_string(),
        RecordedValue::F64(bits) => {
            if f64::from_bits(*bits).is_nan() {
                format!("NaN [bits {bits:016x}]")
            } else {
                format!("{:?}", f64::from_bits(*bits))
            }
        }
        RecordedValue::I32(value) => value.to_string(),
        RecordedValue::U32(value) => value.to_string(),
        RecordedValue::F32(bits) => {
            if f32::from_bits(*bits).is_nan() {
                format!("NaN [bits {bits:08x}]")
            } else {
                format!("{:?}", f32::from_bits(*bits))
            }
        }
        RecordedValue::Decimal(value) => format!("{}e-{}", value.mantissa(), value.scale()),
        RecordedValue::Str(value) => format!("\"{}\"", preview(value, limit)),
        RecordedValue::Bytes(value) => format!(
            "{} bytes [{}{}]",
            value.len(),
            value
                .iter()
                .take(6)
                .map(|byte| format!("{byte:02x}"))
                .collect::<Vec<_>>()
                .join(" "),
            if value.len() > 6 { " …" } else { "" }
        ),
        RecordedValue::Obj(value) => {
            format!("object #{} token {}", value.host_type.0, value.handle.0)
        }
        RecordedValue::Func(id) => function_ref(record, *id),
        RecordedValue::Closure { func, env } => {
            format!(
                "{} [environment @{}]",
                function_ref(record, *func),
                env.get()
            )
        }
        RecordedValue::Agg(id) => format!(
            "{} @{}",
            record
                .aggregate(*id)
                .map_or("aggregate", |node| aggregate_kind(node.kind)),
            id.get()
        ),
    }
}

fn aggregate(record: &Recording, id: AggregateId) -> String {
    let Some(node) = record.aggregate(id) else {
        return format!("unavailable aggregate @{}", id.get());
    };
    let mut fields = node
        .values
        .iter()
        .take(3)
        .map(|value| atom(record, value, 12))
        .collect::<Vec<_>>()
        .join(", ");
    if node.values.len() > 3 {
        fields.push_str(&format!(", … +{} items", node.values.len() - 3));
    }
    match node.kind {
        AggType::Tuple { .. } => format!("({fields})"),
        AggType::Struct { shape } => format!("struct shape #{} {{{fields}}}", shape.0),
        AggType::Array { shape } => format!("array shape #{} [{fields}]", shape.0),
    }
}

pub(super) fn value(record: &Recording, value: &RecordedValue) -> String {
    if let RecordedValue::Str(text) = value {
        return format!("\"{}\" · text ({} bytes)", preview(text, 60), text.len());
    }
    if let RecordedValue::Agg(id) = value {
        return format!(
            "{} · {} @{}  ↵ open",
            aggregate(record, *id),
            record
                .aggregate(*id)
                .map_or("aggregate", |node| aggregate_kind(node.kind)),
            id.get()
        );
    }
    let kind = match value {
        RecordedValue::Unit => "unit",
        RecordedValue::Bool(_) => "bool",
        RecordedValue::I64(_) => "i64",
        RecordedValue::U64(_) => "u64",
        RecordedValue::F64(_) => "f64",
        RecordedValue::I32(_) => "i32",
        RecordedValue::U32(_) => "u32",
        RecordedValue::F32(_) => "f32",
        RecordedValue::Decimal(_) => "decimal",
        RecordedValue::Str(_) => "text",
        RecordedValue::Bytes(_) => "bytes",
        RecordedValue::Obj(_) => "host object",
        RecordedValue::Func(_) => "function",
        RecordedValue::Closure { .. } => "closure · ↵ open environment",
        RecordedValue::Agg(_) => unreachable!(),
    };
    format!("{} · {kind}", atom(record, value, 60))
}

pub(super) fn arguments(record: &Recording, values: &[RecordedValue]) -> String {
    let mut output = values
        .iter()
        .take(2)
        .map(|value| match value {
            RecordedValue::Agg(id) => aggregate(record, *id),
            _ => atom(record, value, 16),
        })
        .collect::<Vec<_>>()
        .join(", ");
    if values.len() > 2 {
        output.push_str(&format!(", … +{}", values.len() - 2));
    }
    output
}

pub(super) fn values(record: &Recording, values: &[RecordedValue]) -> String {
    let contents = arguments(record, values);
    if values.len() == 1 {
        contents
    } else {
        format!("({contents})")
    }
}

fn registers(mut values: impl Iterator<Item = Reg>) -> String {
    let visible = values
        .by_ref()
        .take(8)
        .map(|reg| reg.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let omitted = values.count();
    if omitted == 0 {
        visible
    } else {
        format!("{visible}, … +{omitted} more")
    }
}

fn assignment(registers: RegList<'_>, expression: String) -> String {
    if registers.is_empty() {
        expression
    } else {
        format!("{} = {expression}", self::registers(registers.iter()))
    }
}

pub(super) fn instruction(program: &Program, instruction: InstrView<'_>) -> String {
    match instruction.operands() {
        Operands::Call(execution_tape::disasm::CallOperands { callee, args, .. })
        | Operands::TailCall { callee, args, .. } => {
            let callee = match callee {
                CallTarget::HostSig(id, _) => format!("host {}", host(program, id)),
                CallTarget::Func(id) => format!("call {}", function(program, id)),
                CallTarget::Indirect { callee, call_sig } => {
                    format!("call {callee} [signature #{}]", call_sig.0)
                }
                CallTarget::Link { link, name } => match name {
                    Some(name) => format!("call link {name}"),
                    None => format!("call link #{}", link.0),
                },
                CallTarget::GuardedLink { link, name, keys } => {
                    let keys = registers(keys.iter());
                    match name {
                        Some(name) => format!("call guarded link {name} [keys {keys}]"),
                        None => format!("call guarded link #{} [keys {keys}]", link.0),
                    }
                }
            };
            let expression = format!("{callee}({})", registers(args.iter()));
            if let Operands::Call(call) = instruction.operands() {
                assignment(call.rets, expression)
            } else {
                format!("tail {expression}")
            }
        }
        Operands::Ret { rets, .. } => format!("return {}", registers(rets.iter())),
        Operands::ThrowRef { exn, .. } => format!("rethrow {exn}"),
        Operands::Throw { tag, payload, .. } => format!(
            "throw {}({})",
            exception_tag(program, tag),
            registers(payload.iter())
        ),
        Operands::BrTable {
            index,
            targets,
            default,
        } => {
            format!(
                "dispatch {index} ({} targets) else {default:04x}",
                targets.len()
            )
        }
        Operands::Jmp { pc_target } => format!("goto {pc_target:04x}"),
        Operands::Br {
            cond,
            pc_true,
            pc_false,
        } => format!("if {cond} goto {pc_true:04x} else {pc_false:04x}"),
        Operands::Block { params } => format!("join ({})", registers(params.iter())),
        Operands::JmpArgs { pc_target, args } => {
            format!("goto {pc_target:04x} ({})", registers(args.iter()))
        }
        Operands::BrArgs {
            cond,
            pc_true,
            pc_false,
            ..
        } => format!(
            "if {cond} goto {pc_true:04x} ({}) else {pc_false:04x} ({})",
            registers(
                instruction
                    .edge(0)
                    .into_iter()
                    .flat_map(|edge| edge.args.iter())
            ),
            registers(
                instruction
                    .edge(1)
                    .into_iter()
                    .flat_map(|edge| edge.args.iter())
            )
        ),
        Operands::Simple => {
            let expression = if let Some(value) = instruction.const_value() {
                match value {
                    ConstValue::Unit => "()".into(),
                    ConstValue::Bool(value) => value.to_string(),
                    ConstValue::I64(value) => value.to_string(),
                    ConstValue::U64(value) => format!("{value}u64"),
                    ConstValue::F64Bits(bits) => {
                        format!("{:?}f64 [bits {bits:016x}]", f64::from_bits(bits))
                    }
                    ConstValue::I32(value) => format!("{value}i32"),
                    ConstValue::U32(value) => format!("{value}u32"),
                    ConstValue::F32Bits(bits) => {
                        format!("{:?}f32 [bits {bits:08x}]", f32::from_bits(bits))
                    }
                    ConstValue::Decimal(value) => {
                        format!("{}e-{}", value.mantissa(), value.scale())
                    }
                    ConstValue::Str(value) => format!("\"{}\"", preview(value, 32)),
                    ConstValue::Bytes(value) => format!("bytes[{}]", value.len()),
                }
            } else {
                let immediate = instruction
                    .input_index()
                    .map_or_else(String::new, |index| format!(" [{index}]"));
                format!(
                    "{:?}({}){immediate}",
                    instruction.opcode(),
                    registers(instruction.reads())
                )
            };
            let mut writes = instruction.writes();
            let first = writes.next();
            match (first, writes.next()) {
                (None, _) => expression,
                (Some(reg), None) => format!("{reg} = {expression}"),
                _ => format!("{} = {expression}", registers(instruction.writes())),
            }
        }
    }
}

/// Format a diagnostic without allocating an arbitrarily large aggregate-shape description.
pub(super) fn diagnostic(value: &impl std::fmt::Display) -> String {
    use std::fmt::Write;
    struct Bounded {
        text: String,
        remaining: usize,
    }
    impl Write for Bounded {
        fn write_str(&mut self, text: &str) -> std::fmt::Result {
            for ch in text.chars() {
                if self.remaining == 0 {
                    return Err(std::fmt::Error);
                }
                self.text.push(ch);
                self.remaining -= 1;
            }
            Ok(())
        }
    }
    let mut output = Bounded {
        text: String::new(),
        remaining: 600,
    };
    if write!(output, "{value}").is_err() {
        output.text.push('…');
    }
    preview(&output.text, 601)
}
