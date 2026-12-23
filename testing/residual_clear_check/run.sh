#!/bin/sh
# Run the residual-layout and clear-list tests without the Windows decoder.
# Pass --mutate to verify that the reuse test catches deliberately wrong lists.
set -eu

here=$(cd "$(dirname "$0")" && pwd)
source="$here/../../crates/rav1g/src/host/residual.rs"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
trap 'exit 130' INT TERM HUP

build() {
  "${RUSTC:-rustc}" --edition 2024 --test "$1" -o "$work/check"
}
build "$source"
"$work/check"

expect_rejected() {
  sed "$2" "$source" > "$work/mutant.rs"
  if cmp -s "$source" "$work/mutant.rs"; then
    echo "residual_clear_check: the error '$1' does not fit the source any more" >&2
    exit 1
  fi
  build "$work/mutant.rs"
  status=0
  "$work/check" --exact tests::clears_what_the_predictions_read_on_slot_reuse > "$work/mutant.log" 2>&1 || status=$?
  if [ "$status" != 101 ] || ! grep -q '^test tests::clears_what_the_predictions_read_on_slot_reuse .* FAILED' "$work/mutant.log"; then
    cat "$work/mutant.log" >&2
    echo "residual_clear_check: expected a mismatch for $1" >&2
    exit 1
  fi
  echo "residual_clear_check: rejected $1"
}

if [ "${1:-}" = "--mutate" ]; then
  expect_rejected 'an area with residuals left out' 's/all || used != 0/all || used > 1/'
  expect_rejected 'the row in the place of the column' 's/(area % cols) | ((area \/ cols) << 16)/(area \/ cols) | ((area % cols) << 16)/'
  expect_rejected 'a column too few' 's/(((width + 127) & !127) >> 6,/((((width + 127) \& !127) >> 6) - 1,/'
fi
