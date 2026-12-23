#!/bin/sh
# Compares unscaled inter kernels with libaom's C code on a Linux host (gcc, g++, no GPU).
#
#   sh testing/inter_check/run.sh            the check; exit code 0 = identical
#   sh testing/inter_check/run.sh --mutate   also proves the check can fail:
#                                            copies of the shaders with one
#                                            detail changed must all be rejected
# Further arguments go to the check (--cases N, --seed S, -v).
set -eu

here=$(cd "$(dirname "$0")" && pwd)
src="$here/../.."
shaders="$src/libav1/dx/shaders"
warp="$here/../warp_check"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
trap 'exit 130' INT TERM HUP
# No run of the check may hang, in seconds.
check_timeout=1200
mutant_timeout=600

mutate=0
if [ "${1:-}" = "--mutate" ]; then
  mutate=1
  shift
fi

# HLSL to C++, as testing/warp_check/run.sh does it: drop attributes, semantics and register bindings,
# turn the constant buffers into globals, rename the entry point, spell out the swizzles C++ has no syntax
# for, and include the generated form of what a shader includes. The shader code itself is untouched.
to_cpp() {
  sed -E \
    -e 's/\[numthreads\([^]]*\)\]//' \
    -e 's/\[(unroll|loop|branch)\]//g' \
    -e 's/: *SV_[A-Za-z]+//g' \
    -e 's/: *register\([a-z0-9]+\)//g' \
    -e 's/^cbuffer +[A-Za-z_0-9]+ *\{/namespace {/' \
    -e 's/void main\(/void shader_main(/' \
    -e 's/\.xy;/.xy();/' \
    -e '/^int2 filter_line2_hbd\(/,/^}/ s/\bl1\.x\b/l1/g' \
    -e 's/\bdouble\b/gpu_double/g' \
    -e 's/#include "([a-z0-9_]+)\.(h|hlsl)"/#include "\1.gen.h"/' \
    "$1"
}

for name in inter_common.h inter_unscaled.h \
  inter_main_v2.hlsl inter_main_v2_hbd.hlsl \
  inter_compound_v2.hlsl inter_compound_v2_hbd.hlsl \
  inter_ext_borders.hlsl inter_ext_borders_hbd.hlsl; do
  to_cpp "$shaders/$name" > "$work/${name%.*}.gen.h"
done
cp "$here/../common/int24_checked.h" "$work/int24.gen.h"
if grep -q '^groupshared' "$work"/*.gen.h; then
  echo "inter_check: a shader with group memory; this check runs the threads of a group one after the other" >&2
  exit 1
fi

# libaom's C code of this tree, built once: the reference (the glue of warp_check).
mkdir "$work/ref"
for f in av1/common/reconinter.c av1/common/warped_motion.c av1/common/convolve.c av1/common/scale.c \
  aom_dsp/blend_a64_mask.c aom_dsp/blend_a64_hmask.c aom_dsp/blend_a64_vmask.c aom_dsp/aom_convolve.c; do
  gcc -O2 -w -DNDEBUG -I "$src/libav1" -I "$src/libav1/build" -c -o "$work/ref/$(basename "$f" .c).o" "$src/libav1/$f" &
done
gcc -O2 -Wall -DNDEBUG -I "$src/libav1" -I "$src/libav1/build" -I "$warp" -c -o "$work/ref/ref_glue.o" "$warp/ref_glue.c" &
wait
for f in reconinter warped_motion convolve scale blend_a64_mask blend_a64_hmask blend_a64_vmask aom_convolve ref_glue; do
  if [ ! -f "$work/ref/$f.o" ]; then
    echo "inter_check: $f did not compile" >&2
    exit 1
  fi
done

# $1: directory with the generated files, also takes the objects and the binary. The shaders are built as
# the translation units of warp_check (kind 3: the inter constants, no group memory; kind 2: the borders).
build() {
  flags="-std=c++17 -O2 -fwrapv -Wall -Wno-unknown-pragmas -Wno-unused -Wno-parentheses -Wno-sign-compare"
  flags="$flags -I $1 -I $here -include $here/inter_ops.h"
  rm -f "$1"/*.o
  for shader in inter_main_v2:3 inter_main_v2_hbd:3 \
    inter_compound_v2:3 inter_compound_v2_hbd:3 inter_ext_borders:2 inter_ext_borders_hbd:2; do
    name=${shader%:*}
    # shellcheck disable=SC2086
    g++ $flags -DSHADER_FILE="\"$name.gen.h\"" -DSHADER_NS="ns_$name" -DSHADER_API="${name}_api" \
      -DSHADER_KIND="${shader#*:}" -c -o "$1/$name.o" "$warp/shader_tu.cpp" &
  done
  # The scheduler's code goes into this one: inter_ops.h, in front of every file, already includes its header.
  # shellcheck disable=SC2086
  g++ $flags -DGROUP_SCHED_IMPLEMENTATION -c -o "$1/inter_check.o" "$here/inter_check.cpp" &
  wait
  g++ -o "$1/inter_check" "$1"/*.o "$work"/ref/*.o
}

build "$work"
timeout -k 10 "$check_timeout" "$work/inter_check" "$@"

if [ "$mutate" = 1 ]; then
  # file @ sed expression @ what it breaks
  mutants='inter_unscaled.gen.h@0,/phase_x == 0/s//phase_x == 1/@default copy phase
inter_unscaled.gen.h@s/(8 - InterLineBias)/(7 - InterLineBias)/@default single-reference horizontal rounding
inter_unscaled.gen.h@s/1024 - 128 \* InterLineBias/1023 - 128 * InterLineBias/@default single-reference two-pass rounding
inter_unscaled.gen.h@s/(words.y >> shift) | ((words.z << (24 - shift)) << 8)/(words.y >> shift)/@default unaligned HBD row packing
inter_unscaled.gen.h@s/clamp(y + input_row, 0, height)/clamp(y + input_row, 0, height + 1)/@default vertical bottom edge
inter_unscaled.gen.h@s/(4 + prediction.row\[i\]) >> 3/(3 + prediction.row[i]) >> 3/@default compound vertical predictor rounding
inter_unscaled.gen.h@s/if ((h0.x | h1.w) == 0)/if (true)/@six taps of a sharp filter, horizontal
inter_unscaled.gen.h@s/if ((v0.x | v1.w) == 0)/if (true)/@six taps of a sharp filter, vertical
inter_unscaled.gen.h@s/(h0.x | h1.w | v0.x | v1.w) == 0/(h0.x | h1.w) == 0/@six taps in two passes with a sharp vertical filter
inter_unscaled.gen.h@s/(h0.x | h1.w | v0.x | v1.w) == 0/(v0.x | v1.w) == 0/@six taps in two passes with a sharp horizontal filter
inter_common.gen.h@/^int4 filter_line6(/,/^}/ s/(l.z >> 0)/(l.z >> 8)/@the last sample of the six taps, 8 bits
inter_common.gen.h@/^int4 filter_line6_hbd(/,/^}/ s/(l1 >> 0)/(l1 >> 16)/@the last sample of the six taps, 10 bits
inter_compound_v2.gen.h@s/inter_predict(x, y, block.w,/inter_predict(x, y, block.z,/@default compound second reference motion
inter_compound_v2.gen.h@s/const int weight0 = (block.y >> 17) \& 15;/const int weight0 = 8;/@default compound distance weight
inter_compound_v2.gen.h@s/(8 - InterCompoundBias)/(7 - InterCompoundBias)/@default compound final rounding'
  mkdir "$work/mutant"
  echo "$mutants" | while IFS='@' read -r file expr what; do
    cp "$work"/*.gen.h "$work/mutant/"
    sed -e "$expr" "$work/$file" > "$work/mutant/$file"
    if cmp -s "$work/$file" "$work/mutant/$file"; then
      echo "inter_check: mutation '$what' did not apply" >&2
      exit 1
    fi
    build "$work/mutant"
    status=0
    timeout -k 10 "$mutant_timeout" "$work/mutant/inter_check" "$@" --fail-fast > "$work/mutant/log" 2>&1 ||
      status=$?
    if [ "$status" != 1 ] || ! grep -q '^MISMATCH' "$work/mutant/log"; then
      cat "$work/mutant/log" >&2
      echo "inter_check: the mutant '$what' did not yield a mismatch (exit $status)" >&2
      exit 1
    fi
    echo "inter_check: mutant rejected as expected: $what"
  done
fi
