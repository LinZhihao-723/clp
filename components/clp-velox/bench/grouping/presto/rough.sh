#!/usr/bin/env bash
# Complete results against the truth, then a whole session of the runner with Presto.
#   rough.sh <directory of oracle/run.sh> <directory for the results> <name> [arguments of run.py...]
set -o errexit -o nounset -o pipefail
HERE=$(dirname "$(readlink -f "$0")"); truth=$1 out=$2 name=$3; shift 3
"$HERE/session-full.sh" "$truth" "$out/full-$name" Q7:union
"$HERE/../runner/session.sh" "$out/$name.jsonl" --engine presto --full "$out/$name-full.jsonl.gz" "$@"
python3 "$HERE/check_full.py" "$truth/full" "$out/$name-full.jsonl.gz"
