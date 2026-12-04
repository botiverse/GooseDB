#!/bin/sh
# Copyright 2026 GooseDB Developers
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
test "$#" -eq 1
wheel="$(CDPATH= cd -- "$(dirname -- "$1")" && pwd)/$(basename "$1")"
repo=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"
unset GOOSE_LIB_PATH PYTHONPATH
python3 -m venv venv
python3 -I "$repo/scripts/verify-python-package.py" "$wheel"
venv/bin/python -m pip install --no-deps --no-index "$wheel"
venv/bin/python - <<'PYTHON'
from pathlib import Path
import sys

import goose
from goose import _ffi

package = Path(goose.__file__).resolve().parent
assert package.is_relative_to(Path(sys.prefix).resolve()), package
assert _ffi._library_path().parent == package / "_lib", _ffi._library_path()
print(goose.version())
PYTHON
venv/bin/python -m pip install pyarrow polars
GOOSE_TEST_INSTALLED=1 venv/bin/python -m unittest discover -s "$repo/python/tests"
