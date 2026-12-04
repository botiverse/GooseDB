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

"""Run an authenticated loopback test coordinator until stdin closes."""
import os
import queue
import re
import subprocess
import sys
import tempfile
import threading
from pathlib import Path

binary = Path(__file__).resolve().parents[1] / "target" / "debug" / ("goose.exe" if os.name == "nt" else "goose")
with tempfile.TemporaryDirectory() as tmp:
    token_file = Path(tmp, "token")
    token_file.write_text("sdk-test-fixture", encoding="utf-8")
    env = {k: v for k, v in os.environ.items() if not k.startswith("GOOSE_")}
    command = [str(binary), "serve", "--http", "127.0.0.1:0", "--token-file", str(token_file), "--threads", "2"]
    proc = subprocess.Popen(command, cwd=tmp, env=env, stdout=subprocess.DEVNULL,
                            stderr=subprocess.PIPE, text=True)
    ready = queue.Queue()

    def read_startup():
        for line in proc.stderr:
            match = re.search(r"Console & HTTP API\s*:\s*(http://127\.0\.0\.1:\d+)", line)
            if match:
                ready.put(match[1])
        ready.put(None)

    threading.Thread(target=read_startup, daemon=True).start()
    try:
        endpoint = ready.get(timeout=15)
        if endpoint is None:
            raise RuntimeError("Test coordinator exited during startup")
        print(endpoint, flush=True)
        sys.stdin.read()
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
