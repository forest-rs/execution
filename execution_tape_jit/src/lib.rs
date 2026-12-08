// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Native code for `execution_tape` kernels, compiled with Cranelift.
//!
//! A [`Kernel`] is a verified pure scalar function in a public, scalar form. A [`Jit`]
//! translates that form to native code, and the [`CompiledKernel`] it returns runs over columns
//! of rows with [`Kernel::run`]'s contract: the same results, the same fuel per row, and the
//! same lowest trapping row, pc, span and trap.
//!
//! Native code computes every row up to the first that traps, whether at an instruction or by
//! running out of fuel. It stops there, and [`Kernel::run`] computes that row again from its
//! inputs, which is exact because rows are pure, to report its trap exactly.
//!
//! Results follow the VM's floating-point contract: every result that is not NaN has the bits
//! the interpreter computes, a result is NaN exactly when the interpreter's is, and operations
//! that only move or change a sign bit keep every bit. The sign and payload of an arithmetic NaN
//! are unspecified, and come from the hardware. Most operations compile to native instructions;
//! the transcendental functions, `pow`, float remainder and rounding half away from zero call out
//! to the Rust the interpreter runs for them.
//!
//! Compiled kernels may be shared between threads and run concurrently. Each holds its own
//! executable memory, at least a page, until it is dropped.
//!
//! ```
//! use execution_tape::asm::{FunctionSig, ProgramBuilder, Reg};
//! use execution_tape::kernel::{Column, ColumnMut, Kernel, KernelScratch, Scalar};
//! use execution_tape::program::ValueType;
//! use execution_tape_jit::Jit;
//!
//! // fn(x: f32, scale: f32) -> f32 { x * scale + 1.0 }
//! let mut pb = ProgramBuilder::new();
//! let f = pb
//!     .declare_function(FunctionSig {
//!         arg_types: vec![ValueType::F32, ValueType::F32],
//!         ret_types: vec![ValueType::F32],
//!     })
//!     .unwrap();
//! let mut a = pb.function_asm(f).unwrap();
//! let (x, scale) = (Reg(1), Reg(2));
//! let one = a.alloc_register(ValueType::F32);
//! let y = a.alloc_register(ValueType::F32);
//! a.f32_mul(y, x, scale)
//!     .const_f32(one, 1.0)
//!     .f32_add(y, y, one)
//!     .ret(Reg::EFFECT, &[y]);
//! pb.define_function(f, a).unwrap();
//! let program = pb.build_verified().unwrap();
//!
//! let jit = Jit::new().unwrap();
//! let compiled = jit.compile(Kernel::new(&program, f).unwrap()).unwrap();
//! let xs = [1.0_f32, 2.0, 3.0];
//! let mut out = [0.0_f32; 3];
//! compiled
//!     .run(
//!         &[Column::F32(&xs), Column::Uniform(Scalar::F32(10.0))],
//!         &mut [ColumnMut::F32(&mut out)],
//!         1_000,
//!         &mut KernelScratch::new(),
//!     )
//!     .unwrap();
//! assert_eq!(out, [11.0, 21.0, 31.0]);
//! ```

mod codegen;
mod helpers;
mod memory;

use core::fmt;

use cranelift_codegen::isa::OwnedTargetIsa;
use execution_tape::kernel::{Column, ColumnMut, Kernel, KernelRunError, KernelScratch, Scalar};
use execution_tape::opcode::Opcode;

use crate::codegen::Input;
use crate::memory::CodeMemory;

/// Why a kernel did not compile.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CompileError {
    /// Cranelift does not support this machine.
    Target(String),
    /// An instruction has no native translation.
    Unsupported {
        /// Its index among the kernel's instructions.
        index: usize,
        /// What it is.
        opcode: Opcode,
    },
    /// Cranelift rejected the generated code.
    Codegen(String),
    /// [`Jit::compile_for`] was given a different number of input kinds than the kernel has
    /// parameters.
    InputKinds {
        /// The kernel's parameters.
        params: usize,
        /// The kinds given.
        kinds: usize,
    },
}

impl fmt::Display for CompileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Target(why) => write!(f, "no native target: {why}"),
            Self::Unsupported { index, opcode } => write!(
                f,
                "instruction {index} (`{}`) has no native translation",
                opcode.mnemonic()
            ),
            Self::Codegen(why) => write!(f, "code generation failed: {why}"),
            Self::InputKinds { params, kinds } => write!(
                f,
                "{kinds} input kinds for a kernel with {params} parameters"
            ),
        }
    }
}

/// How a kernel compiled by [`Jit::compile_for`] receives one of its inputs.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum InputKind {
    /// A value for each row: any [`Column`] but [`Column::Uniform`].
    Column,
    /// One value for every row: [`Column::Uniform`].
    Uniform,
}

impl InputKind {
    /// The kind of `column`.
    #[must_use]
    pub fn of(column: &Column<'_>) -> Self {
        match column {
            Column::Uniform(_) => Self::Uniform,
            _ => Self::Column,
        }
    }
}

impl std::error::Error for CompileError {}

/// A compiler of kernels for this machine.
///
/// It holds what every compilation shares: the target, detected once, and its settings. Share
/// one between threads to compile from each.
#[derive(Clone)]
pub struct Jit {
    isa: OwnedTargetIsa,
    listings: bool,
}

impl fmt::Debug for Jit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Jit")
            .field("target", &self.isa.triple().to_string())
            .field("listings", &self.listings)
            .finish()
    }
}

impl Jit {
    /// A compiler for this machine.
    ///
    /// # Errors
    ///
    /// [`CompileError::Target`] when Cranelift cannot target this machine.
    pub fn new() -> Result<Self, CompileError> {
        Ok(Self {
            isa: codegen::host_isa()?,
            listings: false,
        })
    }

    /// This compiler, keeping a [`Listing`] of every kernel it compiles when `keep` is true.
    ///
    /// Listings cost compile time and memory, so compilers keep none by default.
    #[must_use]
    pub fn with_listings(mut self, keep: bool) -> Self {
        self.listings = keep;
        self
    }

    /// The target this compiles for, as a target triple such as `aarch64-apple-darwin`.
    #[must_use]
    pub fn target(&self) -> String {
        self.isa.triple().to_string()
    }

    /// Compiles `kernel` to native code that takes each input as a column or a uniform, as each
    /// run gives it.
    ///
    /// # Errors
    ///
    /// [`CompileError::Unsupported`] when an instruction has no native translation, or
    /// [`CompileError::Codegen`] when Cranelift rejects the generated code or cannot map it.
    pub fn compile(&self, kernel: Kernel) -> Result<CompiledKernel, CompileError> {
        self.build(kernel, None)
    }

    /// Compiles `kernel` to native code for inputs of these kinds, one per parameter.
    ///
    /// Knowing them, the code reads each uniform once per run rather than once per row, and
    /// finds each column's row from its type's size. A run whose inputs are of other kinds is
    /// computed by [`Kernel::run`] instead, with the same results; [`CompiledKernel::fits`]
    /// tells whether inputs are of these kinds.
    ///
    /// # Errors
    ///
    /// As [`Self::compile`], and [`CompileError::InputKinds`] when `inputs` does not have one
    /// kind per parameter.
    pub fn compile_for(
        &self,
        kernel: Kernel,
        inputs: &[InputKind],
    ) -> Result<CompiledKernel, CompileError> {
        if inputs.len() != kernel.params().len() {
            return Err(CompileError::InputKinds {
                params: kernel.params().len(),
                kinds: inputs.len(),
            });
        }
        self.build(kernel, Some(inputs.to_vec()))
    }

    fn build(
        &self,
        kernel: Kernel,
        inputs: Option<Vec<InputKind>>,
    ) -> Result<CompiledKernel, CompileError> {
        let compiled = codegen::compile(&self.isa, &kernel, inputs.as_deref(), self.listings)?;
        #[expect(
            unsafe_code,
            reason = "the generated function has exactly this signature"
        )]
        // SAFETY: `codegen::compile` defines the function with the target's default calling
        // convention, which is the C convention, and these parameter and result types.
        let entry = unsafe { core::mem::transmute::<*const u8, Entry>(compiled.entry) };
        Ok(CompiledKernel {
            kernel,
            inputs,
            entry,
            code_size: compiled.code_size,
            listing: compiled.listing,
            memory: compiled.memory,
        })
    }
}

/// What Cranelift made of a kernel, kept when [`Jit::with_listings`] asks for it.
///
/// Every CLIF instruction that comes from a kernel instruction is marked with its pc, which
/// Cranelift writes as [`execution_tape::disasm`] writes a pc (`@001c`), so the CLIF lines up
/// with the function's bytecode disassembly; a block's fuel check carries its first
/// instruction's pc. The row loop
/// around the instructions is unmarked, as are values the optimizer made anew. Its
/// [`fmt::Display`] shows all three texts under headings.
#[derive(Clone, Debug)]
pub struct Listing {
    pub(crate) clif: String,
    pub(crate) optimized_clif: String,
    pub(crate) asm: String,
}

impl Listing {
    /// The function as translated, in Cranelift's IR (CLIF), before any optimization.
    #[must_use]
    pub fn clif(&self) -> &str {
        &self.clif
    }

    /// The function after Cranelift's optimizations, as it was lowered to machine code.
    #[must_use]
    pub fn optimized_clif(&self) -> &str {
        &self.optimized_clif
    }

    /// The machine instructions Cranelift emitted, in the target's assembly syntax, by block.
    ///
    /// This is Cranelift's own listing, written as it emits each instruction: it shows a
    /// conditional branch with both targets (`b.hs label6 ; b label2`) where the final code
    /// falls through to one, its own pseudo-instructions for unwinding and stack probes, and no
    /// byte offsets or pcs.
    #[must_use]
    pub fn asm(&self) -> &str {
        &self.asm
    }
}

impl fmt::Display for Listing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "; CLIF")?;
        writeln!(f, "{}", self.clif.trim_end())?;
        writeln!(f)?;
        writeln!(f, "; optimized CLIF")?;
        writeln!(f, "{}", self.optimized_clif.trim_end())?;
        writeln!(f)?;
        writeln!(f, "; machine code")?;
        writeln!(f, "{}", self.asm.trim_end())
    }
}

/// The compiled entry: runs rows `start..end` and returns the first row it stopped at, or `end`.
type Entry = unsafe extern "C" fn(*const Input, *const *mut u8, u64, u64, u64) -> u64;

/// A kernel compiled to native code.
pub struct CompiledKernel {
    kernel: Kernel,
    /// The kinds the code was compiled for, or `None` for code that takes either.
    inputs: Option<Vec<InputKind>>,
    /// Points into `memory`, which lives as long as this does.
    entry: Entry,
    code_size: usize,
    listing: Option<Listing>,
    #[expect(dead_code, reason = "held for its drop, which frees the code")]
    memory: CodeMemory,
}

impl fmt::Debug for CompiledKernel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompiledKernel")
            .field("kernel", &self.kernel)
            .field("inputs", &self.inputs)
            .field("code_size", &self.code_size)
            .finish_non_exhaustive()
    }
}

impl CompiledKernel {
    /// The kernel this runs.
    #[must_use]
    pub fn kernel(&self) -> &Kernel {
        &self.kernel
    }

    /// The size of the machine code, in bytes. The memory that holds it is rounded up to whole
    /// pages.
    #[must_use]
    pub fn code_size(&self) -> usize {
        self.code_size
    }

    /// The CLIF and machine code this was compiled through, if its [`Jit`] kept listings.
    #[must_use]
    pub fn listing(&self) -> Option<&Listing> {
        self.listing.as_ref()
    }

    /// The input kinds the code was compiled for, or `None` when it takes either kind of each.
    #[must_use]
    pub fn input_kinds(&self) -> Option<&[InputKind]> {
        self.inputs.as_deref()
    }

    /// Whether the native code runs over `inputs`: true unless it was compiled for input kinds
    /// ([`Jit::compile_for`]) that `inputs` are not of. Inputs it does not fit run through
    /// [`Kernel::run`].
    #[must_use]
    pub fn fits(&self, inputs: &[Column<'_>]) -> bool {
        self.inputs.as_ref().is_none_or(|kinds| {
            kinds.len() == inputs.len()
                && kinds
                    .iter()
                    .zip(inputs)
                    .all(|(&kind, column)| kind == InputKind::of(column))
        })
    }

    /// Runs the kernel over every row, as [`Kernel::run`] does, with the same results.
    ///
    /// `scratch` serves the interpreter, which computes the row that traps, if one does, and
    /// every row when the code does not [fit](Self::fits) `inputs`.
    ///
    /// # Errors
    ///
    /// As [`Kernel::run`]: columns that do not fit, or the lowest row's trap.
    pub fn run(
        &self,
        inputs: &[Column<'_>],
        outputs: &mut [ColumnMut<'_>],
        fuel: u64,
        scratch: &mut KernelScratch,
    ) -> Result<(), KernelRunError> {
        let rows = self.kernel.check_columns(inputs, outputs)?;
        if !self.fits(inputs) {
            return self.kernel.run(inputs, outputs, fuel, scratch);
        }
        // Each uniform's value in native byte order at the start of a `u64`, aligned for any
        // scalar.
        let uniforms: Vec<u64> = inputs
            .iter()
            .map(|column| match column {
                Column::Uniform(value) => u64::from_ne_bytes(uniform_bytes(*value)),
                _ => 0,
            })
            .collect();
        let mut start = 0;
        while start < rows {
            // Pointers are taken afresh after an interpreter row, which reborrows the columns.
            let descriptors: Vec<Input> = inputs
                .iter()
                .zip(&uniforms)
                .map(|(column, uniform)| input(column, uniform))
                .collect();
            let results: Vec<*mut u8> = outputs.iter_mut().map(output).collect();
            #[expect(unsafe_code, reason = "running generated code")]
            // SAFETY: `check_columns` showed that every input column of rows holds `rows` values
            // of its parameter's type, and every output column `rows` values of its result's
            // type. The code reads row `r` of input `i` at `ptr + r * stride`, where a uniform's
            // stride is zero and its pointer is into `uniforms`, and writes row `r` of output
            // `j` at `ptr + r * size`, for `start <= r < rows` only, with the scalar's size and
            // alignment. It writes only 0 or 1 to a `bool` column. No reference to a column is
            // used while it runs, and `self.memory` keeps the code mapped.
            let stopped = unsafe {
                (self.entry)(
                    descriptors.as_ptr(),
                    results.as_ptr(),
                    start as u64,
                    rows as u64,
                    fuel,
                )
            };
            let stopped = usize::try_from(stopped).unwrap_or(rows);
            if stopped >= rows {
                break;
            }
            self.interpret_row(stopped, inputs, outputs, fuel, scratch)?;
            // Native code stops only at a row that traps, so this is not reached. Were a
            // translation ever to stop early, the interpreter's results for the row stand and
            // native code carries on after it.
            debug_assert!(
                false,
                "native code stopped at row {stopped}, which finishes"
            );
            start = stopped + 1;
        }
        Ok(())
    }

    /// Computes one row with the interpreter, reporting a trap at the row's own index.
    fn interpret_row(
        &self,
        row: usize,
        inputs: &[Column<'_>],
        outputs: &mut [ColumnMut<'_>],
        fuel: u64,
        scratch: &mut KernelScratch,
    ) -> Result<(), KernelRunError> {
        let inputs: Vec<Column<'_>> = inputs.iter().map(|c| input_row(c, row)).collect();
        let mut outputs: Vec<ColumnMut<'_>> =
            outputs.iter_mut().map(|c| output_row(c, row)).collect();
        self.kernel
            .run(&inputs, &mut outputs, fuel, scratch)
            .map_err(|error| match error {
                KernelRunError::Trap(mut trap) => {
                    trap.row = row;
                    KernelRunError::Trap(trap)
                }
                other => other,
            })
    }
}

/// A uniform's value as its type's native bytes, padded to eight.
fn uniform_bytes(value: Scalar) -> [u8; 8] {
    let mut bytes = [0; 8];
    match value {
        Scalar::Bool(v) => bytes[0] = u8::from(v),
        Scalar::I32(v) => bytes[..4].copy_from_slice(&v.to_ne_bytes()),
        Scalar::U32(v) => bytes[..4].copy_from_slice(&v.to_ne_bytes()),
        Scalar::F32(v) => bytes[..4].copy_from_slice(&v.to_ne_bytes()),
        Scalar::I64(v) => bytes.copy_from_slice(&v.to_ne_bytes()),
        Scalar::U64(v) => bytes.copy_from_slice(&v.to_ne_bytes()),
        Scalar::F64(v) => bytes.copy_from_slice(&v.to_ne_bytes()),
    }
    bytes
}

fn input(column: &Column<'_>, uniform: &u64) -> Input {
    let ptr = match column {
        Column::Bool(v) => v.as_ptr().cast(),
        Column::I32(v) => v.as_ptr().cast(),
        Column::U32(v) => v.as_ptr().cast(),
        Column::I64(v) => v.as_ptr().cast(),
        Column::U64(v) => v.as_ptr().cast(),
        Column::F32(v) => v.as_ptr().cast(),
        Column::F64(v) => v.as_ptr().cast(),
        Column::Uniform(_) => {
            return Input {
                ptr: core::ptr::from_ref(uniform).cast(),
                stride: 0,
            };
        }
    };
    Input {
        ptr,
        stride: u64::from(codegen::size(column.ty())),
    }
}

fn output(column: &mut ColumnMut<'_>) -> *mut u8 {
    match column {
        ColumnMut::Bool(v) => v.as_mut_ptr().cast(),
        ColumnMut::I32(v) => v.as_mut_ptr().cast(),
        ColumnMut::U32(v) => v.as_mut_ptr().cast(),
        ColumnMut::I64(v) => v.as_mut_ptr().cast(),
        ColumnMut::U64(v) => v.as_mut_ptr().cast(),
        ColumnMut::F32(v) => v.as_mut_ptr().cast(),
        ColumnMut::F64(v) => v.as_mut_ptr().cast(),
    }
}

fn input_row<'a>(column: &Column<'a>, row: usize) -> Column<'a> {
    let one = row..row + 1;
    match *column {
        Column::Bool(v) => Column::Bool(&v[one]),
        Column::I32(v) => Column::I32(&v[one]),
        Column::U32(v) => Column::U32(&v[one]),
        Column::I64(v) => Column::I64(&v[one]),
        Column::U64(v) => Column::U64(&v[one]),
        Column::F32(v) => Column::F32(&v[one]),
        Column::F64(v) => Column::F64(&v[one]),
        Column::Uniform(value) => Column::Uniform(value),
    }
}

fn output_row<'a>(column: &'a mut ColumnMut<'_>, row: usize) -> ColumnMut<'a> {
    let one = row..row + 1;
    match column {
        ColumnMut::Bool(v) => ColumnMut::Bool(&mut v[one]),
        ColumnMut::I32(v) => ColumnMut::I32(&mut v[one]),
        ColumnMut::U32(v) => ColumnMut::U32(&mut v[one]),
        ColumnMut::I64(v) => ColumnMut::I64(&mut v[one]),
        ColumnMut::U64(v) => ColumnMut::U64(&mut v[one]),
        ColumnMut::F32(v) => ColumnMut::F32(&mut v[one]),
        ColumnMut::F64(v) => ColumnMut::F64(&mut v[one]),
    }
}
