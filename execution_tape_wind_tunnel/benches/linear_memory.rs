// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Copy 256 big-endian longwords between disjoint regions of host RAM.
//! Compare byte imports with checked wide imports and indexed object fields.
//! The field number is a byte address. No layout or endianness is baked into the VM.

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use execution_tape::{
    asm::{FunctionSig, ProgramBuilder, Reg},
    host::{Host, HostContext, HostError, HostSig, SigHash, ValueRef},
    program::{HostTypeId, ValueType},
    trace::TraceMask,
    value::{FuncId, FuncRef, Obj, ObjHandle, Value},
    verifier::VerifiedProgram,
    vm::{Limits, Vm},
};
use std::hint::black_box;

const LEN: u32 = 1024;
const RAM: Obj = Obj {
    host_type: HostTypeId(1),
    handle: ObjHandle(0),
};

struct Memory(Vec<u8>);
impl Memory {
    fn read(&self, address: u32) -> Option<u32> {
        let bytes = self.0.get(address as usize..)?.first_chunk::<4>()?;
        Some(u32::from_be_bytes(*bytes))
    }

    fn write(&mut self, address: u32, value: u32) -> Option<()> {
        *self.0.get_mut(address as usize..)?.first_chunk_mut::<4>()? = value.to_be_bytes();
        Some(())
    }
}

impl Host for Memory {
    fn call(
        &mut self,
        symbol: &str,
        _: SigHash,
        args: &[ValueRef<'_>],
        rets: &mut [Value],
        _: HostContext<'_, '_>,
    ) -> Result<u64, HostError> {
        match (symbol, args) {
            ("get8", [ValueRef::U32(p)]) => {
                rets[0] = Value::U32(u32::from(
                    *self.0.get(*p as usize).ok_or(HostError::Failed)?,
                ))
            }
            ("put8", [ValueRef::U32(p), ValueRef::U32(x)]) => {
                *self.0.get_mut(*p as usize).ok_or(HostError::Failed)? = *x as u8
            }
            ("get32", [ValueRef::U32(p)]) => {
                rets[0] = Value::U32(self.read(*p).ok_or(HostError::Failed)?)
            }
            ("put32", [ValueRef::U32(p), ValueRef::U32(x)]) => {
                self.write(*p, *x).ok_or(HostError::Failed)?
            }
            _ => return Err(HostError::UnknownSymbol),
        }
        Ok(0)
    }

    fn object_field(&self, obj: Obj, field: u32) -> Option<Value> {
        if obj != RAM {
            return None;
        }
        self.read(field).map(Value::U32)
    }

    fn set_object_field(&mut self, obj: Obj, field: u32, src: Value) -> bool {
        matches!(src, Value::U32(x) if obj == RAM && self.write(field,x).is_some())
    }
}

#[derive(Clone, Copy)]
enum Access {
    Bytes,
    Wide,
    Fields,
}

fn build(access: Access) -> VerifiedProgram {
    use ValueType::{Bool, U32};
    let mut b = ProgramBuilder::new();
    let bytes = matches!(access, Access::Bytes);
    let load = b.host_sig_for(
        if bytes { "get8" } else { "get32" },
        HostSig {
            args: vec![U32],
            rets: vec![U32],
        },
    );
    let store = b.host_sig_for(
        if bytes { "put8" } else { "put32" },
        HostSig {
            args: vec![U32, U32],
            rets: vec![],
        },
    );
    let f = b
        .declare_function(FunctionSig {
            arg_types: vec![ValueType::Obj(RAM.host_type), U32],
            ret_types: vec![],
        })
        .unwrap();
    let mut a = b.function_asm(f).unwrap();
    let (ram, src) = (Reg(1), Reg(2));
    let [dst, end, word, four] = [(); 4].map(|_| a.alloc_register(U32));
    let more = a.alloc_register(Bool);
    let (head, done) = (a.label(), a.label());
    a.const_u32(four, 4)
        .const_u32(end, LEN)
        .u32_add(end, src, end)
        .mov(dst, end);
    a.jmp(head);
    a.place(head).unwrap();
    match access {
        Access::Fields => {
            a.obj_field_at(word, ram, src)
                .obj_set_field_at(ram, dst, word);
        }
        Access::Wide => {
            a.host_call_sig_id(Reg::EFFECT, load, Reg::EFFECT, &[src], &[word])
                .host_call_sig_id(Reg::EFFECT, store, Reg::EFFECT, &[dst, word], &[]);
        }
        Access::Bytes => {
            let [addr, part, shift] = [(); 3].map(|_| a.alloc_register(U32));
            a.host_call_sig_id(Reg::EFFECT, load, Reg::EFFECT, &[src], &[word])
                .const_u32(shift, 8);
            for i in 1..4 {
                a.const_u32(addr, i)
                    .u32_add(addr, src, addr)
                    .host_call_sig_id(Reg::EFFECT, load, Reg::EFFECT, &[addr], &[part])
                    .u32_shl(word, word, shift)
                    .u32_or(word, word, part);
            }
            for i in 0..4 {
                a.const_u32(addr, i)
                    .u32_add(addr, dst, addr)
                    .const_u32(shift, 24 - i * 8)
                    .u32_shr(part, word, shift)
                    .host_call_sig_id(Reg::EFFECT, store, Reg::EFFECT, &[addr, part], &[]);
            }
        }
    }
    a.u32_add(src, src, four)
        .u32_add(dst, dst, four)
        .u32_lt(more, src, end)
        .br(more, head, done);
    a.place(done).unwrap();
    a.ret(Reg::EFFECT, &[]);
    b.define_function(f, a).unwrap();
    b.build_verified().unwrap()
}

fn linear_memory(c: &mut Criterion) {
    let mut group = c.benchmark_group("linear_memory");
    group.throughput(Throughput::Bytes(LEN.into()));
    for (name, access) in [
        ("byte_imports", Access::Bytes),
        ("wide_imports", Access::Wide),
        ("indexed_fields", Access::Fields),
    ] {
        for offset in [0u32, 1] {
            let start = offset as usize;
            let end = start + LEN as usize;
            let mut ram = Memory(vec![0; end + LEN as usize]);
            for (i, x) in ram.0[start..end].iter_mut().enumerate() {
                *x = (i * 31 + 7) as u8;
            }
            assert_eq!(ram.read(offset), Some(0x07264564));
            let expected = ram.0[start..end].to_vec();
            let mut vm = Vm::new(ram, Limits::default());
            let unit = vm.install(build(access)).unwrap();
            let f = FuncRef::new(unit, FuncId(0));
            let args = [Value::Obj(RAM), Value::U32(offset)];
            let mut out = Vec::new();
            vm.run_into(f, &args, &mut out, TraceMask::NONE, None, None)
                .unwrap();
            assert_eq!(&vm.host().0[end..], expected);
            group.bench_function(format!("{name}/offset_{offset}"), |b| {
                b.iter(|| {
                    vm.run_into(f, black_box(&args), &mut out, TraceMask::NONE, None, None)
                        .unwrap();
                    black_box(&vm.host().0);
                })
            });
        }
    }
    group.finish();
}

// One output word combines three disjoint input planes. The host ABI
// changes between runs, but the pixel operations and loop are identical.
fn masked_program(fields: bool) -> VerifiedProgram {
    use ValueType::{Bool, U32};
    let mut b = ProgramBuilder::new();
    let load = b.host_sig_for(
        "get32",
        HostSig {
            args: vec![U32],
            rets: vec![U32],
        },
    );
    let store = b.host_sig_for(
        "put32",
        HostSig {
            args: vec![U32, U32],
            rets: vec![],
        },
    );
    let f = b
        .declare_function(FunctionSig {
            arg_types: vec![ValueType::Obj(RAM.host_type), U32],
            ret_types: vec![],
        })
        .unwrap();
    let mut a = b.function_asm(f).unwrap();
    let (ram, src) = (Reg(1), Reg(2));
    let [stride, addr, end, fg, bg, mask, four] = [(); 7].map(|_| a.alloc_register(U32));
    let more = a.alloc_register(Bool);
    let (head, done) = (a.label(), a.label());
    a.const_u32(stride, LEN)
        .u32_add(end, src, stride)
        .const_u32(four, 4)
        .jmp(head);
    a.place(head).unwrap();
    a.mov(addr, src);
    for dst in [fg, bg, mask] {
        if fields {
            a.obj_field_at(dst, ram, addr);
        } else {
            a.host_call_sig_id(Reg::EFFECT, load, Reg::EFFECT, &[addr], &[dst]);
        }
        a.u32_add(addr, addr, stride);
    }
    // Select foreground where mask bits are set, background elsewhere.
    a.u32_xor(fg, fg, bg)
        .u32_and(fg, fg, mask)
        .u32_xor(fg, fg, bg);
    if fields {
        a.obj_set_field_at(ram, addr, fg);
    } else {
        a.host_call_sig_id(Reg::EFFECT, store, Reg::EFFECT, &[addr, fg], &[]);
    }
    a.u32_add(src, src, four)
        .u32_lt(more, src, end)
        .br(more, head, done);
    a.place(done).unwrap();
    a.ret(Reg::EFFECT, &[]);
    b.define_function(f, a).unwrap();
    b.build_verified().unwrap()
}

fn masked_blit(c: &mut Criterion) {
    let mut group = c.benchmark_group("masked_blit");
    group.throughput(Throughput::Bytes(LEN.into()));
    for (name, fields) in [("wide_imports", false), ("indexed_fields", true)] {
        let n = LEN as usize;
        let mut ram = Memory(vec![0; 4 * n]);
        let mut expected = Vec::with_capacity(n);
        for i in 0..n {
            let (fg, bg, mask) = ((i * 31 + 5) as u8, (i * 17 + 9) as u8, (i * 7 + 2) as u8);
            ram.0[i] = fg;
            ram.0[n + i] = bg;
            ram.0[2 * n + i] = mask;
            expected.push((fg & mask) | (bg & !mask));
        }
        let mut vm = Vm::new(ram, Limits::default());
        let unit = vm.install(masked_program(fields)).unwrap();
        let f = FuncRef::new(unit, FuncId(0));
        let args = [Value::Obj(RAM), Value::U32(0)];
        let mut out = Vec::new();
        vm.run_into(f, &args, &mut out, TraceMask::NONE, None, None)
            .unwrap();
        assert_eq!(&vm.host().0[3 * n..], expected);
        group.bench_function(name, |b| {
            b.iter(|| {
                vm.run_into(f, black_box(&args), &mut out, TraceMask::NONE, None, None)
                    .unwrap();
                black_box(&vm.host().0);
            })
        });
    }
    group.finish();
}

criterion_group!(benches, linear_memory, masked_blit);
criterion_main!(benches);
