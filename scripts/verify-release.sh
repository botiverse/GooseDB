#!/bin/sh
# Copyright 2026 Brisk Developers
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#     http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

set -eu
build_dir=$(cd "$1" && pwd)
source_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
cc=${CC:-cc}

version=$("$build_dir/brisk" --version)
case "$version" in
    "brisk "[0-9]*) printf '%s\n' "$version" ;;
    *) printf 'Unexpected version output: %s\n' "$version" >&2; exit 1 ;;
esac

case "$(uname -s)" in
    Darwin)
        shared="$build_dir/libbrisk_dataframe.dylib"
        nm -gU "$shared" >"$scratch/raw-exports"
        awk '{print substr($NF, 2)}' "$scratch/raw-exports" >"$scratch/exports"
        otool -D "$shared" >"$scratch/install-name"
        grep -Fx '@rpath/libbrisk_dataframe.dylib' "$scratch/install-name"
        set -- -framework Security -framework CoreFoundation -liconv
        ;;
    Linux)
        shared="$build_dir/libbrisk_dataframe.so"
        nm -D --defined-only "$shared" >"$scratch/raw-exports"
        awk '{print $NF}' "$scratch/raw-exports" >"$scratch/exports"
        readelf -d "$shared" >"$scratch/soname"
        grep -F '(SONAME)' "$scratch/soname" | grep -F '[libbrisk_dataframe.so]'
        set -- -lgcc_s -lutil -lrt -lpthread -lm -ldl
        ;;
    *)
        printf 'Unsupported release host\n' >&2
        exit 1
        ;;
esac

cat >"$scratch/expected" <<'EOF'
brisk_db_close
brisk_db_open
brisk_session_apply_workspace
brisk_session_cancel
brisk_session_close
brisk_session_import_arrow_stream
brisk_session_last_error
brisk_session_open
brisk_session_progress
brisk_session_query_arrow_stream
brisk_version
EOF
LC_ALL=C sort "$scratch/exports" >"$scratch/sorted"
diff -u "$scratch/expected" "$scratch/sorted"

"$cc" -std=c11 -Wall -Wextra -Werror -I "$source_dir/../crates/brisk-dataframe/include" \
    "$source_dir/brisk-c-abi-smoke.c" "$shared" "-Wl,-rpath,$build_dir" -o "$scratch/shared"
"$scratch/shared" "$scratch/shared-a" "$scratch/shared-b"
"$cc" -std=c11 -Wall -Wextra -Werror -I "$source_dir/../crates/brisk-dataframe/include" \
    "$source_dir/brisk-c-abi-smoke.c" "$build_dir/libbrisk_dataframe.a" "$@" -o "$scratch/static"
"$scratch/static" "$scratch/static-a" "$scratch/static-b"
printf 'Eleven C exports verified. C11 shared and static binaries passed.\n'
