#!/bin/bash
# argon_digest_shard.sh <shard> <shards>: the buffer digests of a part of the Argon streams with each build of builds.txt (a line each:
# <name> <run id of a native build> <jobs> <flags>), and whether the builds agree. A stream without a digest has its exit code.
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd); shard=$1 shards=$2
python3 -I "$here/obu2ivf_shard.py" argon-streams ivf "$shard" "$shards" || exit 2
mkdir -p out/digests
one() {
  # shellcheck disable=SC2086
  text=$(timeout -s KILL 900 "$tool" $flags "$1" 2> /dev/null); code=$?
  line=$(printf '%s\n' "$text" | grep -E '^(PARSE|BUF)DIGEST' | cut -d' ' -f3-)
  echo "$1 exit=$code ${line:-no digest}"
}
export -f one
first=
while read -r name run jobs flags; do
  gh run download "$run" --repo "$GITHUB_REPOSITORY" --name "rav1g-parse-check-$run" --dir "tool-$name" || exit 2
  chmod +x "tool-$name/rav1g-parse-check"; tool=$PWD/tool-$name/rav1g-parse-check; export tool flags
  start=$SECONDS
  (cd ivf && find . -name '*.ivf' -printf '%s %P\n' | sort -rn | cut -d' ' -f2 | xargs -P "$jobs" -I{} bash -c 'one {}') | sort > "out/digests/$name.txt"
  echo "DIGESTS $shard $name: $(wc -l < "out/digests/$name.txt") streams, $(grep -c 'no digest' "out/digests/$name.txt") without a digest, $((SECONDS - start)) s"
  if [ -z "$first" ]; then first=$name
  elif diff "out/digests/$first.txt" "out/digests/$name.txt" > "out/digests/diff-$name.txt"; then echo "DIGESTS $shard $name: as $first"
  else echo "DIGESTS $shard $name: DIFFERS from $first in $(grep -c '^>' "out/digests/diff-$name.txt") streams"; head -n 6 "out/digests/diff-$name.txt"; bad=1; fi
done < "$here/builds.txt"
exit "${bad:-0}"
