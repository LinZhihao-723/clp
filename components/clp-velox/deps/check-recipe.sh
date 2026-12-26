#!/usr/bin/env bash
# Checks that the output directory belongs to this version of the scripts, and records the version in a new one.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd); source "$here/env.sh"
recipe=$(cd "$here" && find . -type f -print0 | LC_ALL=C sort -z | xargs -0 sha256sum | sha256sum | cut -d ' ' -f 1)
if [[ ! -e $V/recipe.sha256 && ! -e $PREFIX ]]; then
    mkdir -p "$V"
    echo "$recipe" > "$V/recipe.sha256"
fi
if [[ $(cat "$V/recipe.sha256" 2>/dev/null) != "$recipe" ]]; then
    echo "$V was built by another version of $here. Remove it, or set V to another directory." >&2
    exit 1
fi
