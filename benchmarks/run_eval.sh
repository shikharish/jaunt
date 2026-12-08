#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

OUT_FILE="${1:-benchmarks/eval_results.json}"

echo "[jaunt] Building release head-to-head eval benchmark..."
cargo build --release --example eval_bench --quiet
./target/release/examples/eval_bench "$OUT_FILE"
