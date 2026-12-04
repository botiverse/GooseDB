#!/usr/bin/env bash
set -euo pipefail
root="$RUNNER_TEMP/q18"
probe=.github/allocator-check
file=crates/goose-dataframe/src/allocator.rs
uv venv --python 3.12 "$RUNNER_TEMP/allocator-env"
py="$RUNNER_TEMP/allocator-env/bin/python"
uv pip install --python "$py" 'duckdb==2.0.1' 'pyarrow==26.0.1' 'pyiceberg[sql-sqlite]==0.12.0'
cargo build --release --locked -p goose-io --example tpchgen
target/release/examples/tpchgen --sf 10 --out "$root"
"$py" "$probe/run.py" "$root" prepare
cp "$file" "$RUNNER_TEMP/allocator.rs"
if [[ $RUNNER_OS == macOS ]]; then
    settings=(system decay-0 decay-1000 decay-5000 decay-10000)
else
    settings=(page-4k page-64k)
fi
for variant in "${settings[@]}"; do
    cp "$RUNNER_TEMP/allocator.rs" "$file"
    if [[ $variant == system ]]; then
        python3 - "$file" <<'END'
import sys
from pathlib import Path
p = Path(sys.argv[1])
p.write_text(p.read_text().replace("#[global_allocator]", ""))
END
    elif [[ $RUNNER_OS == macOS ]]; then
        sed -i.bak -E "s/background_thread:true,dirty_decay_ms:[0-9]+/dirty_decay_ms:${variant#decay-}/" "$file"
    elif [[ $variant == page-4k ]]; then
        export AARCH64_UNKNOWN_LINUX_GNU_JEMALLOC_SYS_WITH_LG_PAGE=12
    else
        export AARCH64_UNKNOWN_LINUX_GNU_JEMALLOC_SYS_WITH_LG_PAGE=16
    fi
    rm -f "$file.bak"
    cargo build --release --locked --bin goose
    cp target/release/goose "$RUNNER_TEMP/goose-$variant"
done
uname -m
getconf PAGESIZE
for block in 1 2 3; do
    order=(page-4k page-64k)
    if [[ $block == 2 ]]; then order=(page-64k page-4k); fi
    for variant in "${order[@]}"; do
        "$py" "$probe/run.py" "$root" "$RUNNER_TEMP/goose-$variant" | tee -a allocator-results.jsonl
    done
done
