// Copyright 2026 the Execution Tape Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Procedural texture generation: one guest function evaluated for every texel of a tile.
//!
//! Each case fills a 64×64 tile. `stripes` is straight-line `f32` formula work with one branch;
//! `noise` loops over four octaves of hashed value noise. `run_into` evaluates every texel as
//! its own run on a parked VM with reused argument and result buffers, the way an embedding
//! drives the VM today. `kernel` evaluates the whole tile in one `Kernel::run` over coordinate
//! columns, with the parameters as uniform columns. `native` is the Rust reference, which
//! computes the same bits. Program construction, installation, kernel preparation and tile
//! coordinates are outside timing; every case checks its tile against the reference before it
//! is timed.

use std::hint::black_box;
use std::sync::Arc;

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use execution_tape::host::{Host, HostContext, HostError, SigHash, ValueRef};
use execution_tape::kernel::{Column, ColumnMut, Kernel, KernelScratch, Scalar};
use execution_tape::trace::TraceMask;
use execution_tape::value::{FuncId, FuncRef, Value};
use execution_tape::verifier::VerifiedProgram;
use execution_tape::vm::{Limits, Vm};

#[path = "support/procedural.rs"]
mod procedural;

use procedural::{NOISE_PARAMS, STRIPES_PARAMS, TILE};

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
        Err(HostError::UnknownSymbol)
    }
}

fn parked(program: Arc<VerifiedProgram>) -> (Vm<NoHost>, FuncRef) {
    let mut vm = Vm::new(
        NoHost,
        Limits {
            fuel: 1_000,
            max_call_depth: 1,
            max_host_calls: 0,
            ..Limits::default()
        },
    );
    let unit = vm.install(program).unwrap();
    (vm, FuncRef::new(unit, FuncId(0)))
}

/// Evaluates `entry` once per texel, appending each texel's results to `out`.
fn run_tile(
    vm: &mut Vm<NoHost>,
    entry: FuncRef,
    texel_args: impl Fn(usize, &mut Vec<Value>),
    args: &mut Vec<Value>,
    results: &mut Vec<Value>,
    out: &mut Vec<f32>,
) {
    out.clear();
    for texel in 0..TILE * TILE {
        args.clear();
        texel_args(texel, args);
        results.clear();
        vm.run_into(entry, args, results, TraceMask::NONE, None, None)
            .unwrap();
        out.extend(results.iter().map(|value| match value {
            Value::F32(x) => *x,
            other => panic!("unexpected result {other:?}"),
        }));
    }
}

fn bench(c: &mut Criterion) {
    let (us, vs) = tile_coordinates();
    let mut group = c.benchmark_group("procedural");
    group.throughput(Throughput::Elements((TILE * TILE) as u64));

    let [freq, base] = STRIPES_PARAMS;
    let stripes_native = || -> Vec<f32> {
        (0..TILE * TILE)
            .flat_map(|i| procedural::stripes_native(us[i], vs[i], freq, base))
            .collect()
    };
    let expected = stripes_native();
    let (mut vm, entry) = parked(procedural::stripes());
    let (mut args, mut results, mut out) = (Vec::new(), Vec::new(), Vec::new());
    let stripes_args = |i: usize, args: &mut Vec<Value>| {
        args.extend([us[i], vs[i], freq, base].map(Value::F32));
    };
    run_tile(
        &mut vm,
        entry,
        stripes_args,
        &mut args,
        &mut results,
        &mut out,
    );
    assert_bits_eq(&out, &expected);
    group.bench_function("stripes/run_into", |b| {
        b.iter(|| {
            run_tile(
                &mut vm,
                entry,
                stripes_args,
                &mut args,
                &mut results,
                &mut out,
            );
            black_box(&out);
        });
    });
    let kernel = Kernel::new(&procedural::stripes(), FuncId(0)).unwrap();
    let mut scratch = KernelScratch::new();
    let mut channels = [
        vec![0.0; TILE * TILE],
        vec![0.0; TILE * TILE],
        vec![0.0; TILE * TILE],
    ];
    let mut stripes_kernel = |channels: &mut [Vec<f32>; 3]| {
        let [r, g, b] = channels;
        kernel
            .run(
                &[
                    Column::F32(&us),
                    Column::F32(&vs),
                    Column::Uniform(Scalar::F32(freq)),
                    Column::Uniform(Scalar::F32(base)),
                ],
                &mut [ColumnMut::F32(r), ColumnMut::F32(g), ColumnMut::F32(b)],
                1_000,
                &mut scratch,
            )
            .unwrap();
    };
    stripes_kernel(&mut channels);
    let interleaved: Vec<f32> = (0..TILE * TILE)
        .flat_map(|i| channels.each_ref().map(|c| c[i]))
        .collect();
    assert_bits_eq(&interleaved, &expected);
    group.bench_function("stripes/kernel", |b| {
        b.iter(|| {
            stripes_kernel(&mut channels);
            black_box(&channels);
        });
    });
    group.bench_function("stripes/native", |b| {
        b.iter(|| black_box(stripes_native()));
    });

    let (octaves, frequency) = NOISE_PARAMS;
    let noise_native = || -> Vec<f32> {
        (0..TILE * TILE)
            .map(|i| procedural::noise_native(us[i], vs[i], octaves, frequency))
            .collect()
    };
    let expected = noise_native();
    let (mut vm, entry) = parked(procedural::noise());
    let noise_args = |i: usize, args: &mut Vec<Value>| {
        args.extend([
            Value::F32(us[i]),
            Value::F32(vs[i]),
            Value::I32(octaves),
            Value::F32(frequency),
        ]);
    };
    run_tile(
        &mut vm,
        entry,
        noise_args,
        &mut args,
        &mut results,
        &mut out,
    );
    assert_bits_eq(&out, &expected);
    group.bench_function("noise/run_into", |b| {
        b.iter(|| {
            run_tile(
                &mut vm,
                entry,
                noise_args,
                &mut args,
                &mut results,
                &mut out,
            );
            black_box(&out);
        });
    });
    let kernel = Kernel::new(&procedural::noise(), FuncId(0)).unwrap();
    let mut values = vec![0.0; TILE * TILE];
    let mut noise_kernel = |values: &mut Vec<f32>| {
        kernel
            .run(
                &[
                    Column::F32(&us),
                    Column::F32(&vs),
                    Column::Uniform(Scalar::I32(octaves)),
                    Column::Uniform(Scalar::F32(frequency)),
                ],
                &mut [ColumnMut::F32(values)],
                1_000,
                &mut scratch,
            )
            .unwrap();
    };
    noise_kernel(&mut values);
    assert_bits_eq(&values, &expected);
    group.bench_function("noise/kernel", |b| {
        b.iter(|| {
            noise_kernel(&mut values);
            black_box(&values);
        });
    });
    group.bench_function("noise/native", |b| {
        b.iter(|| black_box(noise_native()));
    });
    group.finish();
}

fn tile_coordinates() -> (Vec<f32>, Vec<f32>) {
    procedural::tile_coordinates()
}

fn assert_bits_eq(actual: &[f32], expected: &[f32]) {
    assert_eq!(actual.len(), expected.len());
    for (i, (a, e)) in actual.iter().zip(expected).enumerate() {
        assert_eq!(a.to_bits(), e.to_bits(), "value {i}: {a} != {e}");
    }
}

criterion_group!(benches, bench);
criterion_main!(benches);
