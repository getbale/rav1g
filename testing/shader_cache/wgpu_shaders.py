#!/usr/bin/env python3
"""Compile rav1g's HLSL shaders to WGSL via DXC (-spirv) and naga.

Usage:
    wgpu_shaders.py --dxc <path/to/dxc> --naga <path/to/naga> --out <dir>

Writes <out>/dx/shaders/wgsl/<name>.wgsl and <out>/shader_set.txt so
crates/rav1g-sys/build.rs can embed them when built with `--features wgpu`
and `RAV1G_WGSL_DIR=<out>`.
"""
import argparse
import glob
import os
import re
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.normpath(os.path.join(HERE, '..', '..'))
SHADERS = os.path.join(REPO, 'libav1', 'dx', 'shaders')

# Binding layout matching crates/rav1g/src/gpu/wgpu.rs:
#   t0.. (read_buffers)    -> @group(0) @binding(0..31)
#   u0.. (write_buffers)   -> @group(0) @binding(32..63)
#   b0.. (constant_blocks) -> @group(0) @binding(64..95)
#   s0.. (samplers)        -> @group(0) @binding(96..127)
DXC_SPIRV_ARGS = [
    '-T', 'cs_6_0', '-E', 'main', '-HV', '2018',
    '-DRAV1G_WGSL',
    '-Wno-ambig-lit-shift',
    '-spirv', '-fspv-target-env=vulkan1.2',
    '-fvk-t-shift', '0', '0',
    '-fvk-u-shift', '32', '0',
    '-fvk-b-shift', '64', '0',
    '-fvk-s-shift', '96', '0',
]

# Keep t-register (binding 0..31) storage buffers as `var<storage, read_write>` (matching
# DXC/naga output) so wgpu allows binding the same buffer (e.g. frame_buffer_pool) to both a
# read slot and a write slot in one dispatch without conflicting STORAGE_READ_ONLY/READ_WRITE usage.
# Also prepend WebGPU `enable subgroups;` + `diagnostic(off, subgroup_uniformity);` when subgroup
# builtins are used so Chrome/Dawn accepts shaders that explicitly vote on active lanes.
def fix_read_bindings(wgsl: str) -> str:
    if 'subgroup' in wgsl and 'diagnostic(off, subgroup_uniformity);' not in wgsl:
        wgsl = 'diagnostic(off, subgroup_uniformity);\n' + wgsl
    return wgsl


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument('--dxc', required=True, help='Path to dxc binary')
    ap.add_argument('--naga', required=True, help='Path to naga binary')
    ap.add_argument('--out', required=True, help='Output root directory')
    args = ap.parse_args()

    wgsl_dir = os.path.join(args.out, 'dx', 'shaders', 'wgsl')
    os.makedirs(wgsl_dir, exist_ok=True)

    shaders = sorted(glob.glob(os.path.join(SHADERS, '*.hlsl')))
    # Optional f16 variants for adapters exposing wgpu::Features::SHADER_F16.
    extra = [
        (
            'cdef_filter_v3_f16',
            os.path.join(SHADERS, 'cdef_filter_v3.hlsl'),
            [
                '-T', 'cs_6_2', '-E', 'main', '-HV', '2018',
                '-DRAV1G_WGSL', '-DRAV1G_CDEF_F16', '-enable-16bit-types',
                '-Wno-ambig-lit-shift',
                '-spirv', '-fspv-target-env=vulkan1.2',
                '-fvk-t-shift', '0', '0',
                '-fvk-u-shift', '32', '0',
                '-fvk-b-shift', '64', '0',
                '-fvk-s-shift', '96', '0',
            ],
        ),
        (
            'loop_restoration_wiener_hbd',
            os.path.join(SHADERS, 'loop_restoration_wiener.hlsl'),
            [*DXC_SPIRV_ARGS, '-DLR_WIENER_HBD_ONLY'],
        ),
    ]
    jobs = [(os.path.splitext(os.path.basename(src))[0], src, DXC_SPIRV_ARGS) for src in shaders] + extra
    failed = []
    with tempfile.TemporaryDirectory() as tmp:
        for name, src, dxc_args in jobs:
            spv = os.path.join(tmp, name + '.spv')
            wgsl = os.path.join(wgsl_dir, name + '.wgsl')

            r = subprocess.run([args.dxc, *dxc_args, '-Fo', spv, src], capture_output=True, text=True)
            if r.returncode != 0:
                failed.append((name, 'dxc', (r.stderr or r.stdout).strip().splitlines()[:2]))
                continue

            r = subprocess.run([args.naga, spv, wgsl], capture_output=True, text=True)
            if r.returncode != 0:
                failed.append((name, 'naga-spv', (r.stderr or r.stdout).strip().splitlines()[:2]))
                continue

            text = open(wgsl, 'r', encoding='utf-8').read()
            fixed = fix_read_bindings(text)
            if fixed != text:
                with open(wgsl, 'w', encoding='utf-8') as f:
                    f.write(fixed)

            r = subprocess.run([args.naga, wgsl], capture_output=True, text=True)
            if r.returncode != 0:
                failed.append((name, 'naga-wgsl', (r.stderr or r.stdout).strip().splitlines()[:2]))
                continue

    if failed:
        print(f'wgpu_shaders: {len(jobs) - len(failed)}/{len(jobs)} OK, {len(failed)} FAILED:', file=sys.stderr)
        for name, stage, lines in failed:
            print(f'  {name} ({stage}): {" | ".join(lines)}', file=sys.stderr)
        return 1

    # Optional raw DXC SPIR-V rolled inter shaders for native Vulkan adapters exposing
    # wgpu::Features::PASSTHROUGH_SHADERS (avoids naga's SPIR-V->WGSL->SPIR-V spill bloat).
    spv_dir = os.path.join(args.out, 'dx', 'shaders', 'spv')
    os.makedirs(spv_dir, exist_ok=True)
    spv_jobs = [
        ('inter_compound_v2_4x4', 'inter_compound_v2.hlsl', '-DRAV1G_COMPOUND_4X4'),
        ('inter_compound_v2_hbd_4x4', 'inter_compound_v2_hbd.hlsl', '-DRAV1G_COMPOUND_4X4'),
        ('inter_compound_diff_luma_4x4', 'inter_compound_diff_luma.hlsl', '-DRAV1G_COMPOUND_4X4'),
        ('inter_compound_diff_luma_hbd_4x4', 'inter_compound_diff_luma_hbd.hlsl', '-DRAV1G_COMPOUND_4X4'),
        ('inter_compound_diff_chroma_4x4', 'inter_compound_diff_chroma.hlsl', '-DRAV1G_COMPOUND_4X4'),
        ('inter_compound_diff_chroma_hbd_4x4', 'inter_compound_diff_chroma_hbd.hlsl', '-DRAV1G_COMPOUND_4X4'),
        ('inter_compound_masked_4x4', 'inter_compound_masked.hlsl', '-DRAV1G_COMPOUND_4X4'),
        ('inter_compound_masked_hbd_4x4', 'inter_compound_masked_hbd.hlsl', '-DRAV1G_COMPOUND_4X4'),
        ('inter_main_v2_rolled', 'inter_main_v2.hlsl', '-DRAV1G_INTER_MAIN_ROLLED'),
        ('inter_main_v2_hbd_rolled', 'inter_main_v2_hbd.hlsl', '-DRAV1G_INTER_MAIN_ROLLED'),
        ('inter_obmc_above_rolled', 'inter_obmc_above.hlsl', '-DRAV1G_INTER_MAIN_ROLLED'),
        ('inter_obmc_above_hbd_rolled', 'inter_obmc_above_hbd.hlsl', '-DRAV1G_INTER_MAIN_ROLLED'),
        ('inter_obmc_left_rolled', 'inter_obmc_left.hlsl', '-DRAV1G_INTER_MAIN_ROLLED'),
        ('inter_obmc_left_hbd_rolled', 'inter_obmc_left_hbd.hlsl', '-DRAV1G_INTER_MAIN_ROLLED'),
    ]
    for out_name, src_file, define in spv_jobs:
        src = os.path.join(SHADERS, src_file)
        dst = os.path.join(spv_dir, out_name + '.spv')
        r = subprocess.run([args.dxc, *DXC_SPIRV_ARGS, define, '-Fo', dst, src], capture_output=True, text=True)
        if r.returncode != 0:
            lines = (r.stderr or r.stdout).strip().splitlines()[:2]
            print(f'  {out_name} (dxc-spv): {" | ".join(lines)}', file=sys.stderr)
            return 1

    dxc_ver = subprocess.run([args.dxc, '--version'], capture_output=True, text=True).stdout.strip().splitlines()[0]
    naga_ver = subprocess.run([args.naga, '--version'], capture_output=True, text=True).stdout.strip().splitlines()[0]
    with open(os.path.join(args.out, 'shader_set.txt'), 'w', encoding='utf-8') as f:
        f.write(f'WGSL ({dxc_ver}; naga {naga_ver})\n')

    print(f'wgpu_shaders: {len(jobs)}/{len(jobs)} WGSL + {len(spv_jobs)} raw SPIR-V shaders compiled to {args.out}')
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
