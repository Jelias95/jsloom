#!/usr/bin/env bash
set -eu
cd "$(dirname "$0")/.."
cargo mutants --no-times --timeout 20 -j "${MUTATION_JOBS:-2}" -C --locked \
  -f src/native/graph.rs -f src/native/bun.rs -f src/cli/setup.rs -f src/node.rs \
  --re 'valid_name|same_inputs|supported|bun_peers|location|lookup|satisfies|matches| in dependencies|init_manager| in highest$'
python3 - <<'PY'
import json
from pathlib import Path

results = json.loads(Path('mutants.out/outcomes.json').read_bytes())
if not results['caught'] or results['caught'] != results['total_mutants']:
    raise SystemExit('Expected every selected mutation to be caught; inspect mutants.out/')
PY
