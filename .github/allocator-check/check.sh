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
    settings=(system decay-1000 decay-5000)
else
    settings=(d1000-p12 d1000-p16 d5000-p12 d5000-p16)
fi
for variant in "${settings[@]}"; do
    cp "$RUNNER_TEMP/allocator.rs" "$file"
    if [[ $variant == system ]]; then
        sed -i.bak 's/^#\[global_allocator\]$//' "$file"
    elif [[ $RUNNER_OS == macOS ]]; then
        sed -i.bak -E "s/background_thread:true,dirty_decay_ms:[0-9]+/dirty_decay_ms:${variant#decay-}/" "$file"
    else
        decay=${variant%%-*}
        export AARCH64_UNKNOWN_LINUX_GNU_JEMALLOC_SYS_WITH_LG_PAGE=${variant##*p}
        sed -i.bak -E "s/dirty_decay_ms:[0-9]+/dirty_decay_ms:${decay#d}/" "$file"
    fi
    rm -f "$file.bak"
    cargo build --release --locked --bin goose
    cp target/release/goose "$RUNNER_TEMP/goose-$variant"
done
uname -m
getconf PAGESIZE
for block in 0 1 2; do
    for ((i=0; i<${#settings[@]}; i++)); do
        variant=${settings[$(((i+block)%${#settings[@]}))]}
        "$py" "$probe/run.py" "$root" "$RUNNER_TEMP/goose-$variant" "$((block+1))" | tee -a allocator-results.jsonl
    done
done
