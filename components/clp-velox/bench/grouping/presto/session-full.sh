#!/usr/bin/env bash
# Runs the chosen SQL without ORDER BY and LIMIT and compares every row with the truth. Takes 2 minutes.
#   session-full.sh <directory of oracle/run.sh> <new directory> [more forms, e.g. Q7:union]
set -o errexit -o nounset -o pipefail
HERE=$(dirname "$(readlink -f "$0")")
truth=$1 out=$2 more=${3:+,$3}
"$HERE/trial.sh" --output "$out" --repeat 3 --full "$out/../$(basename "$out").jsonl.gz" \
    --only "Q1:plan,Q2:plan,Q3:plan,Q4:plan,Q5:plan,Q6:plan,Q7:plan,Q8:plan,Q9:not-null$more"
python3 "$HERE/check_full.py" "$truth/full" "$out/../$(basename "$out").jsonl.gz"
