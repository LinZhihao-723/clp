#!/usr/bin/env bash

# Checks that a library exports the functions of the C interface and nothing else.
# Usage: check-exports.sh <nm> <library>

set -o errexit
set -o nounset
set -o pipefail

expected="clp_columns_abi_version
clp_columns_build_info
clp_columns_close
clp_columns_get_key_texts
clp_columns_get_stats
clp_columns_init
clp_columns_next_batch
clp_columns_open"
exported="$("$1" --dynamic --defined-only "$2" | awk '$2 ~ /^[A-Zuvw]$/ {print $3}' | LC_ALL=C sort)"

if [[ "$exported" != "$expected" ]]; then
    echo >&2 "Unexpected exports:"
    diff >&2 <(echo "$expected") <(echo "$exported") || true
    exit 1
fi
