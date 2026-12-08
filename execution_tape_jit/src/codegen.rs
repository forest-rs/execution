// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Translating a kernel's scalar form to Cranelift IR.
//!
//! The compiled function runs rows `start..end` in order. Each row loads its parameters, runs the
//! kernel's instructions with every slot in a Cranelift variable, and stores its results only at
//! `ret`. A row that traps stops the function, which returns that row's index; it returns `end`
//! when every row finished. Every stop is exact: an instruction stops a row only for the inputs
//! on which it traps, and a block stops it only when the row's remaining fuel cannot pay for the
//! whole block, which ends in its only way out, so the row would run out of fuel within it.
//! Rows are pure, so the caller computes a stopped row again from its inputs with the
//! interpreter, which reports its trap exactly.
//!
//! The signature is
//! `extern "C" fn(inputs: *const Input, outputs: *const *mut u8, start: u64, end: u64, fuel: u64) -> u64`.

use core::mem::{offset_of, size_of};
use std::collections::HashMap;

use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::{
    AbiParam, Block, BlockArg, FuncRef, Function, InstBuilder, MemFlagsData, Signature, SourceLoc,
    Type, UserFuncName, Value, types,
};
use cranelift_codegen::isa::OwnedTargetIsa;
use cranelift_codegen::settings::{self, Configurable};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{FuncId, Linkage, Module};
use execution_tape::kernel::{
    Bank, BinaryOp, CompareOp, ConvertOp, Edge, Kernel, KernelOp, Scalar, ScalarType, Slot, UnaryOp,
};

use crate::helpers::{self, Ty};
use crate::memory::CodeMemory;
use crate::{CompileError, InputKind, Listing};

/// An input column as compiled code reads it: row `r` is at `ptr + r * stride`.
///
/// Compiled code reads these fields at the offsets Rust lays them out at, whatever the target's
/// pointer size and `u64` alignment.
#[repr(C)]
pub(crate) struct Input {
    pub(crate) ptr: *const u8,
    /// Zero for a uniform column.
    pub(crate) stride: u64,
}

/// Compiled code and the memory that holds it.
pub(crate) struct Compiled {
    pub(crate) memory: CodeMemory,
    pub(crate) entry: *const u8,
    pub(crate) code_size: usize,
    pub(crate) listing: Option<Listing>,
}

/// A byte offset into a Rust-laid-out array or struct, as a Cranelift immediate.
fn offset(bytes: usize) -> i32 {
    i32::try_from(bytes).expect("column descriptors are small")
}

/// The target for this machine, configured as compiled kernels need it.
pub(crate) fn host_isa() -> Result<OwnedTargetIsa, CompileError> {
    let isa_error = |e: &dyn core::fmt::Display| CompileError::Target(e.to_string());
    let mut flags = settings::builder();
    let mut set = |name, value| flags.set(name, value).map_err(|e| isa_error(&e));
    set("opt_level", "speed")?;
    // Helpers are called through absolute addresses: no PLT, no colocated libcalls.
    set("is_pic", "false")?;
    set("use_colocated_libcalls", "false")?;
    // A kernel with many live values has a large frame; probe each page of it on entry so it
    // cannot step over a thread's stack guard page.
    set("enable_probestack", "true")?;
    set("probestack_strategy", "inline")?;
    set("probestack_size_log2", "12")?;
    cranelift_native::builder()
        .map_err(|e| isa_error(&e))?
        .finish(settings::Flags::new(flags))
        .map_err(|e| isa_error(&e))
}

fn clif(ty: ScalarType) -> Type {
    match ty {
        ScalarType::Bool => types::I8,
        ScalarType::I32 | ScalarType::U32 => types::I32,
        ScalarType::I64 | ScalarType::U64 => types::I64,
        ScalarType::F32 => types::F32,
        ScalarType::F64 => types::F64,
    }
}

fn helper_ty(ty: Ty) -> Type {
    match ty {
        Ty::F32 => types::F32,
        Ty::F64 => types::F64,
    }
}

/// The byte size of a scalar in a column.
pub(crate) fn size(ty: ScalarType) -> u32 {
    match ty {
        ScalarType::Bool => 1,
        ScalarType::I32 | ScalarType::U32 | ScalarType::F32 => 4,
        ScalarType::I64 | ScalarType::U64 | ScalarType::F64 => 8,
    }
}

const BANKS: [Bank; 5] = [Bank::Bool, Bank::I64, Bank::U64, Bank::F64, Bank::W32];

/// How the compiled code reads a parameter for each row.
#[derive(Copy, Clone)]
enum Feed {
    /// From `ptr + row * stride`, with the stride read from the column descriptor.
    Strided(Value, Value),
    /// From `ptr + row * size`.
    Column(Value),
    /// The same value, read once per call.
    Uniform(Value),
}

/// Every slot an instruction reads or writes.
fn op_slots(kernel: &Kernel, op: &KernelOp, out: &mut Vec<Slot>) {
    match *op {
        KernelOp::Const { dst, .. } => out.push(dst),
        KernelOp::Mov { dst, src } => out.extend([dst, src]),
        KernelOp::Unary { dst, a, .. } | KernelOp::Convert { dst, a, .. } => out.extend([dst, a]),
        KernelOp::Binary { dst, a, b, .. } | KernelOp::Compare { dst, a, b, .. } => {
            out.extend([dst, a, b]);
        }
        KernelOp::Overflowing {
            dst,
            overflow,
            a,
            b,
            ..
        } => out.extend([dst, overflow, a, b]),
        KernelOp::ConvertChecked { dst, flag, a } => out.extend([dst, flag, a]),
        KernelOp::Clamp { dst, a, lo, hi } => out.extend([dst, a, lo, hi]),
        KernelOp::Select { dst, cond, a, b } => out.extend([dst, cond, a, b]),
        KernelOp::Br {
            cond,
            if_true,
            if_false,
        } => {
            out.push(cond);
            for edge in [if_true, if_false] {
                out.extend(kernel.transfers(edge).iter().flat_map(|t| [t.dst, t.src]));
            }
        }
        KernelOp::Jmp { edge } => {
            out.extend(kernel.transfers(edge).iter().flat_map(|t| [t.dst, t.src]));
        }
        KernelOp::Ret { values } => out.extend_from_slice(kernel.slots(values)),
        _ => {}
    }
}

/// Compiles `kernel` for inputs of these kinds, or of either kind when `None`, keeping its
/// [`Listing`] when `listing`.
pub(crate) fn compile(
    isa: &OwnedTargetIsa,
    kernel: &Kernel,
    inputs: Option<&[InputKind]>,
    listing: bool,
) -> Result<Compiled, CompileError> {
    let helpers = helpers::all();
    let mut jit = JITBuilder::with_isa(isa.clone(), cranelift_module::default_libcall_names());
    for helper in &helpers {
        jit.symbol(helper.name, helper.address);
    }
    // Owned from here, so every way out of this function frees what the module maps.
    let mut memory = CodeMemory::new(JITModule::new(jit));
    let module = memory.module();
    let call_conv = module.isa().default_call_conv();
    let pointer = module.target_config().pointer_type();

    let mut helper_ids = HashMap::new();
    for helper in &helpers {
        let mut sig = Signature::new(call_conv);
        sig.params
            .extend(helper.params.iter().map(|&t| AbiParam::new(helper_ty(t))));
        sig.returns.push(AbiParam::new(helper_ty(helper.result)));
        let id = module
            .declare_function(helper.name, Linkage::Import, &sig)
            .map_err(|e| CompileError::Codegen(e.to_string()))?;
        helper_ids.insert(helper.name, id);
    }

    let mut sig = Signature::new(call_conv);
    sig.params.extend([
        AbiParam::new(pointer),
        AbiParam::new(pointer),
        AbiParam::new(types::I64),
        AbiParam::new(types::I64),
        AbiParam::new(types::I64),
    ]);
    sig.returns.push(AbiParam::new(types::I64));
    let entry_id = module
        .declare_function("kernel", Linkage::Export, &sig)
        .map_err(|e| CompileError::Codegen(e.to_string()))?;

    let frontend = module.target_config();
    let mut context = module.make_context();
    context.func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
    let mut fb_context = FunctionBuilderContext::new();
    let builder = FunctionBuilder::new(&mut context.func, &mut fb_context);
    let mut cg = Gen::new(kernel, builder, module, &helper_ids, pointer);
    cg.function(inputs)?;
    cg.builder.seal_all_blocks();
    cg.builder.finalize(frontend);

    let clif = listing.then(|| context.func.display().to_string());
    context.set_disasm(listing);
    module
        .define_function(entry_id, &mut context)
        .map_err(|e| CompileError::Codegen(format!("{e:?}")))?;
    let listing = clif.map(|clif| Listing {
        clif,
        optimized_clif: context.func.display().to_string(),
        asm: context
            .compiled_code()
            .and_then(|code| code.vcode.clone())
            .unwrap_or_default(),
    });
    let code_size = context
        .compiled_code()
        .map_or(0, |code| code.code_buffer().len());
    module.clear_context(&mut context);
    module
        .finalize_definitions()
        .map_err(|e| CompileError::Codegen(e.to_string()))?;
    let entry = module.get_finalized_function(entry_id);
    Ok(Compiled {
        memory,
        entry,
        code_size,
        listing,
    })
}

struct Gen<'a, 'b> {
    kernel: &'a Kernel,
    builder: FunctionBuilder<'b>,
    module: &'a mut JITModule,
    helper_ids: &'a HashMap<&'static str, FuncId>,
    helper_refs: HashMap<&'static str, FuncRef>,
    pointer: Type,
    /// A variable per slot of each bank, with the Cranelift type it is kept in.
    vars: [Vec<(Variable, Type)>; 5],
    row: Variable,
    fuel: Variable,
    /// The row loop's head, which checks for the next row.
    head: Block,
    /// The block that stops the function at the current row.
    bail: Block,
    /// For each instruction that starts a block: the block that charges its fuel, and the
    /// block of its instructions.
    starts: Vec<Option<(Block, Block)>>,
}

impl<'a, 'b> Gen<'a, 'b> {
    fn new(
        kernel: &'a Kernel,
        mut builder: FunctionBuilder<'b>,
        module: &'a mut JITModule,
        helper_ids: &'a HashMap<&'static str, FuncId>,
        pointer: Type,
    ) -> Self {
        // A 32-bit slot read only as `f32` lives in a float variable; one read as an integer
        // anywhere lives in an integer variable and is reinterpreted where read as `f32`.
        let mut slots = Vec::new();
        for instruction in kernel.instructions() {
            op_slots(kernel, instruction.op(), &mut slots);
        }
        slots.extend_from_slice(kernel.params());
        let mut w32_float = vec![true; kernel.slot_count(Bank::W32) as usize];
        for slot in &slots {
            if slot.bank() == Bank::W32 && slot.ty() != ScalarType::F32 {
                w32_float[slot.index() as usize] = false;
            }
        }
        let mut vars: [Vec<(Variable, Type)>; 5] = Default::default();
        for (bank, vars) in BANKS.iter().zip(&mut vars) {
            let count = kernel.slot_count(*bank) as usize;
            let kept: Vec<Type> = match bank {
                Bank::Bool => vec![types::I8; count],
                Bank::I64 | Bank::U64 => vec![types::I64; count],
                Bank::F64 => vec![types::F64; count],
                Bank::W32 => w32_float
                    .iter()
                    .map(|&float| if float { types::F32 } else { types::I32 })
                    .collect(),
            };
            for ty in kept {
                vars.push((builder.declare_var(ty), ty));
            }
        }
        let row = builder.declare_var(types::I64);
        let fuel = builder.declare_var(types::I64);
        let head = builder.create_block();
        let bail = builder.create_block();
        let starts = vec![None; kernel.instructions().len()];
        Self {
            kernel,
            builder,
            module,
            helper_ids,
            helper_refs: HashMap::new(),
            pointer,
            vars,
            row,
            fuel,
            head,
            bail,
            starts,
        }
    }

    fn var(&self, slot: Slot) -> (Variable, Type) {
        let bank = BANKS
            .iter()
            .position(|&b| b == slot.bank())
            .expect("every bank is listed");
        self.vars[bank][slot.index() as usize]
    }

    /// The slot's value, as its type.
    fn read(&mut self, slot: Slot) -> Value {
        let (var, kept) = self.var(slot);
        let value = self.builder.use_var(var);
        let ty = clif(slot.ty());
        if kept == ty {
            value
        } else {
            self.builder.ins().bitcast(ty, MemFlagsData::new(), value)
        }
    }

    fn write(&mut self, slot: Slot, value: Value) {
        let (var, kept) = self.var(slot);
        let value = if self.builder.func.dfg.value_type(value) == kept {
            value
        } else {
            self.builder.ins().bitcast(kept, MemFlagsData::new(), value)
        };
        self.builder.def_var(var, value);
    }

    fn call(&mut self, name: &'static str, args: &[Value]) -> Value {
        let func = match self.helper_refs.get(name) {
            Some(&func) => func,
            None => {
                let id = self.helper_ids[name];
                let func = self.module.declare_func_in_func(id, self.builder.func);
                self.helper_refs.insert(name, func);
                func
            }
        };
        let call = self.builder.ins().call(func, args);
        self.builder.inst_results(call)[0]
    }

    /// Continues in a new block when `stop` holds, stopping at this row.
    fn bail_if(&mut self, stop: Value) {
        let next = self.builder.create_block();
        self.builder.ins().brif(stop, self.bail, &[], next, &[]);
        self.builder.switch_to_block(next);
    }

    fn function(&mut self, kinds: Option<&[InputKind]>) -> Result<(), CompileError> {
        let kernel = self.kernel;
        let instructions = kernel.instructions();

        // Blocks start at the entry, at every edge target and after every terminator.
        let mut is_start = vec![false; instructions.len()];
        if let Some(first) = is_start.first_mut() {
            *first = true;
        }
        for (index, instruction) in instructions.iter().enumerate() {
            match *instruction.op() {
                KernelOp::Br {
                    if_true, if_false, ..
                } => {
                    for edge in [if_true, if_false] {
                        if let Some(start) = is_start.get_mut(edge.target()) {
                            *start = true;
                        }
                    }
                }
                KernelOp::Jmp { edge } => {
                    if let Some(start) = is_start.get_mut(edge.target()) {
                        *start = true;
                    }
                }
                _ => {}
            }
            if instruction.is_terminator()
                && let Some(start) = is_start.get_mut(index + 1)
            {
                *start = true;
            }
        }
        for (index, start) in is_start.iter().enumerate() {
            if *start {
                let charge = self.builder.create_block();
                let body = self.builder.create_block();
                self.starts[index] = Some((charge, body));
            }
        }

        // Entry: read the column descriptors once.
        let entry = self.builder.create_block();
        self.builder.append_block_params_for_function_params(entry);
        self.builder.switch_to_block(entry);
        let [inputs, outputs, start, end, fuel] = self.builder.block_params(entry)[..] else {
            unreachable!("the signature has five parameters")
        };
        let trusted = MemFlagsData::trusted();
        let mut columns = Vec::new();
        for (i, &slot) in kernel.params().iter().enumerate() {
            let at = i * size_of::<Input>();
            let ptr = self.builder.ins().load(
                self.pointer,
                trusted,
                inputs,
                offset(at + offset_of!(Input, ptr)),
            );
            columns.push(match kinds.map(|kinds| kinds[i]) {
                None => Feed::Strided(ptr, {
                    self.builder.ins().load(
                        types::I64,
                        trusted,
                        inputs,
                        offset(at + offset_of!(Input, stride)),
                    )
                }),
                Some(InputKind::Column) => Feed::Column(ptr),
                // Read once for every row this call runs.
                Some(InputKind::Uniform) => {
                    Feed::Uniform(self.builder.ins().load(clif(slot.ty()), trusted, ptr, 0))
                }
            });
        }
        let mut results = Vec::new();
        for i in 0..kernel.result_types().len() {
            let at = offset(i * size_of::<*mut u8>());
            results.push(self.builder.ins().load(self.pointer, trusted, outputs, at));
        }
        // Slots need no initial value: the verifier rejects a read of a register that is not
        // written first on every path, so each row writes a slot before it reads it.
        self.builder.def_var(self.row, start);
        let head = self.head;
        self.builder.ins().jump(head, &[]);

        // The row loop.
        self.builder.switch_to_block(head);
        let row = self.builder.use_var(self.row);
        let done = self
            .builder
            .ins()
            .icmp(IntCC::UnsignedGreaterThanOrEqual, row, end);
        let exit = self.builder.create_block();
        let body = self.builder.create_block();
        self.builder.ins().brif(done, exit, &[], body, &[]);
        self.builder.switch_to_block(exit);
        let row = self.builder.use_var(self.row);
        self.builder.ins().return_(&[row]);

        self.builder.switch_to_block(body);
        self.builder.def_var(self.fuel, fuel);
        let row = self.builder.use_var(self.row);
        for (&slot, &feed) in kernel.params().iter().zip(&columns) {
            let value = match feed {
                Feed::Uniform(value) => value,
                Feed::Strided(ptr, stride) => {
                    let offset = self.builder.ins().imul(row, stride);
                    let offset = self.cast_offset(offset);
                    let addr = self.builder.ins().iadd(ptr, offset);
                    self.builder.ins().load(clif(slot.ty()), trusted, addr, 0)
                }
                Feed::Column(ptr) => {
                    let offset = self
                        .builder
                        .ins()
                        .imul_imm_s(row, i64::from(size(slot.ty())));
                    let offset = self.cast_offset(offset);
                    let addr = self.builder.ins().iadd(ptr, offset);
                    self.builder.ins().load(clif(slot.ty()), trusted, addr, 0)
                }
            };
            self.write(slot, value);
        }
        let first = self.starts[0].map(|(charge, _)| charge);
        match first {
            Some(charge) => {
                self.builder.ins().jump(charge, &[]);
            }
            None => {
                self.builder.ins().jump(self.bail, &[]);
            }
        }

        self.builder.switch_to_block(self.bail);
        let row = self.builder.use_var(self.row);
        self.builder.ins().return_(&[row]);

        let mut terminated = true;
        for (index, instruction) in instructions.iter().enumerate() {
            self.builder.set_srcloc(SourceLoc::new(instruction.pc().0));
            if let Some((charge, body)) = self.starts[index] {
                if !terminated {
                    // Falling into a block that edges also reach: its fuel is already paid.
                    self.builder.ins().jump(body, &[]);
                }
                self.builder.switch_to_block(charge);
                let end = instructions[index..]
                    .iter()
                    .position(|i| i.is_terminator())
                    .map_or(instructions.len() - index, |n| n + 1);
                let cost = i64::try_from(end).unwrap_or(i64::MAX);
                let fuel = self.builder.use_var(self.fuel);
                let short = self
                    .builder
                    .ins()
                    .icmp_imm_s(IntCC::UnsignedLessThan, fuel, cost);
                let rest = self.builder.ins().iadd_imm_s(fuel, -cost);
                self.builder.def_var(self.fuel, rest);
                self.builder.ins().brif(short, self.bail, &[], body, &[]);
                self.builder.switch_to_block(body);
            }
            terminated = instruction.is_terminator();
            self.op(index, instruction.op(), &results)?;
        }
        if !terminated {
            // Verified code ends in a terminator; stop the row if it somehow does not.
            self.builder.ins().jump(self.bail, &[]);
        }
        Ok(())
    }

    fn cast_offset(&mut self, offset: Value) -> Value {
        if self.pointer == types::I64 {
            offset
        } else {
            self.builder.ins().ireduce(self.pointer, offset)
        }
    }

    fn jump_edge(&mut self, edge: Edge) {
        for transfer in self.kernel.transfers(edge) {
            let value = self.read(transfer.src);
            self.write(transfer.dst, value);
        }
        let (charge, _) = self.starts[edge.target()].expect("edge targets start blocks");
        self.builder.ins().jump(charge, &[]);
    }

    fn constant(&mut self, value: Scalar) -> Value {
        let ins = self.builder.ins();
        match value {
            Scalar::Bool(v) => ins.iconst(types::I8, i64::from(v)),
            Scalar::I32(v) => ins.iconst(types::I32, i64::from(v)),
            Scalar::U32(v) => ins.iconst(types::I32, i64::from(v)),
            Scalar::I64(v) => ins.iconst(types::I64, v),
            Scalar::U64(v) => ins.iconst(types::I64, v.cast_signed()),
            Scalar::F32(v) => ins.f32const(v),
            Scalar::F64(v) => ins.f64const(v),
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one arm per operation keeps the translation auditable"
    )]
    fn op(&mut self, index: usize, op: &KernelOp, results: &[Value]) -> Result<(), CompileError> {
        use ScalarType as T;
        let unsupported = || CompileError::Unsupported {
            index,
            opcode: self.kernel.instructions()[index].opcode(),
        };
        match *op {
            KernelOp::Nop => {}
            KernelOp::Const { dst, value } => {
                let value = self.constant(value);
                self.write(dst, value);
            }
            KernelOp::Mov { dst, src } => {
                let value = self.read(src);
                self.write(dst, value);
            }
            KernelOp::Unary { op, dst, a } => {
                let x = self.read(a);
                let float = matches!(a.ty(), T::F32 | T::F64);
                let f32 = a.ty() == T::F32;
                let pick = |f32_name, f64_name| if f32 { f32_name } else { f64_name };
                let value = match op {
                    UnaryOp::Neg if float => self.builder.ins().fneg(x),
                    UnaryOp::Abs if float => self.builder.ins().fabs(x),
                    UnaryOp::Floor if float => self.builder.ins().floor(x),
                    UnaryOp::Ceil if float => self.builder.ins().ceil(x),
                    UnaryOp::Trunc if float => self.builder.ins().trunc(x),
                    UnaryOp::Nearest if float => self.builder.ins().nearest(x),
                    UnaryOp::RoundHalfAway if float => self.call(
                        pick("et_round_half_away_f32", "et_round_half_away_f64"),
                        &[x],
                    ),
                    UnaryOp::Sqrt if float => self.builder.ins().sqrt(x),
                    UnaryOp::Exp if float => self.call(pick("et_exp_f32", "et_exp_f64"), &[x]),
                    UnaryOp::Ln if float => self.call(pick("et_ln_f32", "et_ln_f64"), &[x]),
                    UnaryOp::Sin if float => self.call(pick("et_sin_f32", "et_sin_f64"), &[x]),
                    UnaryOp::Cos if float => self.call(pick("et_cos_f32", "et_cos_f64"), &[x]),
                    UnaryOp::Not if a.ty() == T::Bool => self.builder.ins().bxor_imm_s(x, 1),
                    UnaryOp::Clz if matches!(a.ty(), T::U32 | T::U64) => self.builder.ins().clz(x),
                    UnaryOp::Ctz if matches!(a.ty(), T::U32 | T::U64) => self.builder.ins().ctz(x),
                    UnaryOp::Popcnt if matches!(a.ty(), T::U32 | T::U64) => {
                        self.builder.ins().popcnt(x)
                    }
                    _ => return Err(unsupported()),
                };
                self.write(dst, value);
            }
            KernelOp::Binary { op, dst, a, b } => {
                let (x, y) = (self.read(a), self.read(b));
                let value = match a.ty() {
                    T::F32 | T::F64 => {
                        let f32 = a.ty() == T::F32;
                        let pick = |f32_name, f64_name| if f32 { f32_name } else { f64_name };
                        match op {
                            BinaryOp::Add => self.builder.ins().fadd(x, y),
                            BinaryOp::Sub => self.builder.ins().fsub(x, y),
                            BinaryOp::Mul => self.builder.ins().fmul(x, y),
                            BinaryOp::Div => self.builder.ins().fdiv(x, y),
                            BinaryOp::CopySign => self.builder.ins().fcopysign(x, y),
                            BinaryOp::Rem => self.call(pick("et_rem_f32", "et_rem_f64"), &[x, y]),
                            BinaryOp::Min => self.min_max(x, y, false, false),
                            BinaryOp::Max => self.min_max(x, y, true, false),
                            BinaryOp::MinNum => self.min_max(x, y, false, true),
                            BinaryOp::MaxNum => self.min_max(x, y, true, true),
                            BinaryOp::Pow => self.call(pick("et_pow_f32", "et_pow_f64"), &[x, y]),
                            BinaryOp::Atan2 => {
                                self.call(pick("et_atan2_f32", "et_atan2_f64"), &[x, y])
                            }
                            _ => return Err(unsupported()),
                        }
                    }
                    T::Bool => match op {
                        BinaryOp::And => self.builder.ins().band(x, y),
                        BinaryOp::Or => self.builder.ins().bor(x, y),
                        BinaryOp::Xor => self.builder.ins().bxor(x, y),
                        _ => return Err(unsupported()),
                    },
                    T::I32 | T::U32 | T::I64 | T::U64 => {
                        let signed = matches!(a.ty(), T::I32 | T::I64);
                        match op {
                            BinaryOp::Add => self.builder.ins().iadd(x, y),
                            BinaryOp::Sub => self.builder.ins().isub(x, y),
                            BinaryOp::Mul => self.builder.ins().imul(x, y),
                            BinaryOp::Div | BinaryOp::Rem => {
                                self.bail_unless_divisible(x, y, signed);
                                match (op, signed) {
                                    (BinaryOp::Div, true) => self.builder.ins().sdiv(x, y),
                                    (BinaryOp::Div, false) => self.builder.ins().udiv(x, y),
                                    (_, true) => self.builder.ins().srem(x, y),
                                    (_, false) => self.builder.ins().urem(x, y),
                                }
                            }
                            BinaryOp::And => self.builder.ins().band(x, y),
                            BinaryOp::Or => self.builder.ins().bor(x, y),
                            BinaryOp::Xor => self.builder.ins().bxor(x, y),
                            // Cranelift shifts and rotates by the amount modulo the width, as
                            // the instructions define.
                            BinaryOp::Shl => self.builder.ins().ishl(x, y),
                            BinaryOp::Shr if signed => self.builder.ins().sshr(x, y),
                            BinaryOp::Shr => self.builder.ins().ushr(x, y),
                            BinaryOp::Rotl => self.builder.ins().rotl(x, y),
                            BinaryOp::Rotr => self.builder.ins().rotr(x, y),
                            _ => return Err(unsupported()),
                        }
                    }
                };
                self.write(dst, value);
            }
            KernelOp::Overflowing {
                op,
                dst,
                overflow,
                a,
                b,
            } => {
                let (x, y) = (self.read(a), self.read(b));
                let signed = matches!(a.ty(), T::I32 | T::I64);
                let ins = self.builder.ins();
                let (value, flag) = match (op, signed) {
                    (BinaryOp::Add, true) => ins.sadd_overflow(x, y),
                    (BinaryOp::Add, false) => ins.uadd_overflow(x, y),
                    (BinaryOp::Sub, true) => ins.ssub_overflow(x, y),
                    (BinaryOp::Sub, false) => ins.usub_overflow(x, y),
                    (BinaryOp::Mul, true) => ins.smul_overflow(x, y),
                    (BinaryOp::Mul, false) => ins.umul_overflow(x, y),
                    _ => return Err(unsupported()),
                };
                self.write(dst, value);
                self.write(overflow, flag);
            }
            KernelOp::Compare { op, dst, a, b } => {
                let (x, y) = (self.read(a), self.read(b));
                let value = match a.ty() {
                    T::F32 | T::F64 => {
                        let cc = match op {
                            CompareOp::Eq => FloatCC::Equal,
                            CompareOp::Ne => FloatCC::NotEqual,
                            CompareOp::Lt => FloatCC::LessThan,
                            CompareOp::Gt => FloatCC::GreaterThan,
                            CompareOp::Le => FloatCC::LessThanOrEqual,
                            CompareOp::Ge => FloatCC::GreaterThanOrEqual,
                        };
                        self.builder.ins().fcmp(cc, x, y)
                    }
                    ty => {
                        let signed = matches!(ty, T::I32 | T::I64);
                        let cc = match (op, signed) {
                            (CompareOp::Eq, _) => IntCC::Equal,
                            (CompareOp::Ne, _) => IntCC::NotEqual,
                            (CompareOp::Lt, true) => IntCC::SignedLessThan,
                            (CompareOp::Gt, true) => IntCC::SignedGreaterThan,
                            (CompareOp::Le, true) => IntCC::SignedLessThanOrEqual,
                            (CompareOp::Ge, true) => IntCC::SignedGreaterThanOrEqual,
                            (CompareOp::Lt, false) => IntCC::UnsignedLessThan,
                            (CompareOp::Gt, false) => IntCC::UnsignedGreaterThan,
                            (CompareOp::Le, false) => IntCC::UnsignedLessThanOrEqual,
                            (CompareOp::Ge, false) => IntCC::UnsignedGreaterThanOrEqual,
                        };
                        self.builder.ins().icmp(cc, x, y)
                    }
                };
                self.write(dst, value);
            }
            KernelOp::Convert { op, dst, a } => {
                let x = self.read(a);
                let value = self
                    .convert(op, a.ty(), dst.ty(), x)
                    .ok_or_else(unsupported)?;
                self.write(dst, value);
            }
            KernelOp::ConvertChecked { dst, flag, a } => {
                let x = self.read(a);
                let (value, lost) = self
                    .convert_checked(a.ty(), dst.ty(), x)
                    .ok_or_else(unsupported)?;
                self.write(dst, value);
                self.write(flag, lost);
            }
            KernelOp::Clamp { dst, a, lo, hi } => {
                let (x, l, h) = (self.read(a), self.read(lo), self.read(hi));
                // A NaN bound, or bounds out of order, trap; `x` between them keeps its bits.
                let ordered = self.builder.ins().fcmp(FloatCC::LessThanOrEqual, l, h);
                let bad = self.builder.ins().icmp_imm_s(IntCC::Equal, ordered, 0);
                self.bail_if(bad);
                let below = self.builder.ins().fcmp(FloatCC::LessThan, x, l);
                let above = self.builder.ins().fcmp(FloatCC::GreaterThan, x, h);
                let value = self.builder.ins().select(above, h, x);
                let value = self.builder.ins().select(below, l, value);
                self.write(dst, value);
            }
            KernelOp::Select { dst, cond, a, b } => {
                let (c, x, y) = (self.read(cond), self.read(a), self.read(b));
                let value = self.builder.ins().select(c, x, y);
                self.write(dst, value);
            }
            KernelOp::Trap { .. } => {
                self.builder.ins().jump(self.bail, &[]);
            }
            KernelOp::Br {
                cond,
                if_true,
                if_false,
            } => {
                let c = self.read(cond);
                let target = |cg: &mut Self, edge: Edge| -> Block {
                    if edge.is_plain() {
                        cg.starts[edge.target()]
                            .expect("edge targets start blocks")
                            .0
                    } else {
                        cg.builder.create_block()
                    }
                };
                let (yes, no) = (target(self, if_true), target(self, if_false));
                let none: &[BlockArg] = &[];
                self.builder.ins().brif(c, yes, none, no, none);
                for (edge, block) in [(if_true, yes), (if_false, no)] {
                    if !edge.is_plain() {
                        self.builder.switch_to_block(block);
                        self.jump_edge(edge);
                    }
                }
            }
            KernelOp::Jmp { edge } => self.jump_edge(edge),
            KernelOp::Ret { values } => {
                let row = self.builder.use_var(self.row);
                let trusted = MemFlagsData::trusted();
                for (i, &slot) in self.kernel.slots(values).to_vec().iter().enumerate() {
                    let value = self.read(slot);
                    let offset = self
                        .builder
                        .ins()
                        .imul_imm_s(row, i64::from(size(slot.ty())));
                    let offset = self.cast_offset(offset);
                    let addr = self.builder.ins().iadd(results[i], offset);
                    self.builder.ins().store(trusted, value, addr, 0);
                }
                let next = self.builder.ins().iadd_imm_s(row, 1);
                self.builder.def_var(self.row, next);
                let head = self.head;
                self.builder.ins().jump(head, &[]);
            }
            _ => return Err(unsupported()),
        }
        Ok(())
    }

    /// The lesser (or with `max`, greater) of `x` and `y`, ordering `-0.0` below `+0.0`. A NaN
    /// operand gives a NaN, unless `num`, where one NaN gives the other operand.
    fn min_max(&mut self, x: Value, y: Value, max: bool, num: bool) -> Value {
        let value = if max {
            self.builder.ins().fmax(x, y)
        } else {
            self.builder.ins().fmin(x, y)
        };
        if !num {
            return value;
        }
        let x_nan = self.builder.ins().fcmp(FloatCC::Unordered, x, x);
        let y_nan = self.builder.ins().fcmp(FloatCC::Unordered, y, y);
        let value = self.builder.ins().select(y_nan, x, value);
        self.builder.ins().select(x_nan, y, value)
    }

    fn bail_unless_divisible(&mut self, x: Value, y: Value, signed: bool) {
        let zero = self.builder.ins().icmp_imm_s(IntCC::Equal, y, 0);
        self.bail_if(zero);
        if signed {
            let ty = self.builder.func.dfg.value_type(x);
            let min = if ty == types::I32 {
                i64::from(i32::MIN)
            } else {
                i64::MIN
            };
            let is_min = self.builder.ins().icmp_imm_s(IntCC::Equal, x, min);
            let minus_one = self.builder.ins().icmp_imm_s(IntCC::Equal, y, -1);
            let overflow = self.builder.ins().band(is_min, minus_one);
            self.bail_if(overflow);
        }
    }

    /// Stops the row unless `lo < x < hi`, comparing in `f64`; NaN stops it too.
    fn bail_outside(&mut self, x: Value, lo: f64, hi: f64) {
        let ty = self.builder.func.dfg.value_type(x);
        let x = if ty == types::F32 {
            self.builder.ins().fpromote(types::F64, x)
        } else {
            x
        };
        let lo = self.builder.ins().f64const(lo);
        let hi = self.builder.ins().f64const(hi);
        let above = self.builder.ins().fcmp(FloatCC::GreaterThan, x, lo);
        let below = self.builder.ins().fcmp(FloatCC::LessThan, x, hi);
        let inside = self.builder.ins().band(above, below);
        let outside = self.builder.ins().icmp_imm_s(IntCC::Equal, inside, 0);
        self.bail_if(outside);
    }

    fn convert(
        &mut self,
        op: ConvertOp,
        from: ScalarType,
        to: ScalarType,
        x: Value,
    ) -> Option<Value> {
        use ConvertOp::{Bits, Saturate, Value as Exact, Wrap};
        use ScalarType::{F32, F64, I32, I64, U32, U64};
        // Two's complement bounds of the source, compared after widening.
        let i32_min = i64::from(i32::MIN);
        let i32_max = i64::from(i32::MAX);
        let u32_max = i64::from(u32::MAX);
        Some(match (op, from, to) {
            (Exact, I32, I64) => self.builder.ins().sextend(types::I64, x),
            (Exact, U32, U64 | I64) => self.builder.ins().uextend(types::I64, x),
            (Exact, I64, I32) => {
                let low = self
                    .builder
                    .ins()
                    .icmp_imm_s(IntCC::SignedLessThan, x, i32_min);
                let high = self
                    .builder
                    .ins()
                    .icmp_imm_s(IntCC::SignedGreaterThan, x, i32_max);
                let out = self.builder.ins().bor(low, high);
                self.bail_if(out);
                self.builder.ins().ireduce(types::I32, x)
            }
            (Exact, U64, U32) => {
                let high = self
                    .builder
                    .ins()
                    .icmp_imm_s(IntCC::UnsignedGreaterThan, x, u32_max);
                self.bail_if(high);
                self.builder.ins().ireduce(types::I32, x)
            }
            // A negative source, or an unsigned source with its top bit set, does not fit.
            (Exact, I32, U32) | (Exact, U32, I32) | (Exact, U64, I64) | (Exact, I64, U64) => {
                let negative = self.builder.ins().icmp_imm_s(IntCC::SignedLessThan, x, 0);
                self.bail_if(negative);
                x
            }
            (Wrap, I64 | U64, I32 | U32) => self.builder.ins().ireduce(types::I32, x),
            (Wrap, I32 | U32, I32 | U32) | (Wrap, I64 | U64, I64 | U64) => x,
            (Exact, F32, F64) => self.builder.ins().fpromote(types::F64, x),
            (Exact, F64, F32) => self.builder.ins().fdemote(types::F32, x),
            (Bits, F32, U32) => self
                .builder
                .ins()
                .bitcast(types::I32, MemFlagsData::new(), x),
            (Bits, U32, F32) => self
                .builder
                .ins()
                .bitcast(types::F32, MemFlagsData::new(), x),
            (Bits, F64, U64) => self
                .builder
                .ins()
                .bitcast(types::I64, MemFlagsData::new(), x),
            (Bits, U64, F64) => self
                .builder
                .ins()
                .bitcast(types::F64, MemFlagsData::new(), x),
            // Truncation toward zero fits strictly inside these bounds; outside, or NaN, the
            // interpreter traps, so the row stops for it to report.
            (Exact, F32 | F64, I32) => {
                self.bail_outside(x, -2_147_483_649.0, 2_147_483_648.0);
                self.builder.ins().fcvt_to_sint_sat(types::I32, x)
            }
            (Exact, F32 | F64, U32) => {
                self.bail_outside(x, -1.0, 4_294_967_296.0);
                self.builder.ins().fcvt_to_uint_sat(types::I32, x)
            }
            (Exact, F64, I64) => {
                // -2^63 itself fits; the next f64 below it does not.
                self.bail_outside(x, -9_223_372_036_854_777_856.0, 9_223_372_036_854_775_808.0);
                self.builder.ins().fcvt_to_sint_sat(types::I64, x)
            }
            (Exact, F64, U64) => {
                self.bail_outside(x, -1.0, 18_446_744_073_709_551_616.0);
                self.builder.ins().fcvt_to_uint_sat(types::I64, x)
            }
            // Saturating conversions are Rust's `as`: NaN to zero, clamped to the range.
            (Saturate, F32 | F64, I32) => self.builder.ins().fcvt_to_sint_sat(types::I32, x),
            (Saturate, F32 | F64, U32) => self.builder.ins().fcvt_to_uint_sat(types::I32, x),
            (Saturate, F64, I64) => self.builder.ins().fcvt_to_sint_sat(types::I64, x),
            (Saturate, F64, U64) => self.builder.ins().fcvt_to_uint_sat(types::I64, x),
            (Exact, I32 | I64, F32) => self.builder.ins().fcvt_from_sint(types::F32, x),
            (Exact, I32 | I64, F64) => self.builder.ins().fcvt_from_sint(types::F64, x),
            (Exact, U32 | U64, F32) => self.builder.ins().fcvt_from_uint(types::F32, x),
            (Exact, U32 | U64, F64) => self.builder.ins().fcvt_from_uint(types::F64, x),
            _ => return None,
        })
    }

    /// The conversion and whether it lost information, as the reporting conversions compute.
    fn convert_checked(
        &mut self,
        from: ScalarType,
        to: ScalarType,
        x: Value,
    ) -> Option<(Value, Value)> {
        use ScalarType::{F32, F64, I32, I64, U32, U64};
        Some(match (from, to) {
            (I64, I32) => {
                let v = self.builder.ins().ireduce(types::I32, x);
                let back = self.builder.ins().sextend(types::I64, v);
                (v, self.builder.ins().icmp(IntCC::NotEqual, back, x))
            }
            (I64 | U64, U32) => {
                let v = self.builder.ins().ireduce(types::I32, x);
                let back = self.builder.ins().uextend(types::I64, v);
                (v, self.builder.ins().icmp(IntCC::NotEqual, back, x))
            }
            // The value keeps its bits; it overflowed when the sign bit was set.
            (I32, U32) | (U32, I32) | (I64, U64) | (U64, I64) => (
                x,
                self.builder.ins().icmp_imm_s(IntCC::SignedLessThan, x, 0),
            ),
            (F32 | F64, I32 | U32) => {
                let wide = if from == F32 {
                    self.builder.ins().fpromote(types::F64, x)
                } else {
                    x
                };
                let v = if to == I32 {
                    self.builder.ins().fcvt_to_sint_sat(types::I32, wide)
                } else {
                    self.builder.ins().fcvt_to_uint_sat(types::I32, wide)
                };
                let back = if to == I32 {
                    self.builder.ins().fcvt_from_sint(types::F64, v)
                } else {
                    self.builder.ins().fcvt_from_uint(types::F64, v)
                };
                (v, self.builder.ins().fcmp(FloatCC::NotEqual, back, wide))
            }
            // Exact when in range and the truncation converts back to `x`; NaN is out of range.
            (F64, I64 | U64) => {
                let signed = to == I64;
                let (lo, hi) = if signed {
                    (-9_223_372_036_854_775_808.0, 9_223_372_036_854_775_808.0)
                } else {
                    (0.0, 18_446_744_073_709_551_616.0)
                };
                let v = if signed {
                    self.builder.ins().fcvt_to_sint_sat(types::I64, x)
                } else {
                    self.builder.ins().fcvt_to_uint_sat(types::I64, x)
                };
                let back = if signed {
                    self.builder.ins().fcvt_from_sint(types::F64, v)
                } else {
                    self.builder.ins().fcvt_from_uint(types::F64, v)
                };
                let lo = self.builder.ins().f64const(lo);
                let hi = self.builder.ins().f64const(hi);
                let above = self.builder.ins().fcmp(FloatCC::GreaterThanOrEqual, x, lo);
                let below = self.builder.ins().fcmp(FloatCC::LessThan, x, hi);
                let same = self.builder.ins().fcmp(FloatCC::Equal, back, x);
                let inside = self.builder.ins().band(above, below);
                let exact = self.builder.ins().band(inside, same);
                (v, self.builder.ins().bxor_imm_s(exact, 1))
            }
            _ => return None,
        })
    }
}
