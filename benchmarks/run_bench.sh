#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

OUT_FILE="${1:-benchmarks/results.json}"

echo "[relay] Building optimized release binary & benchmark runner..."
cargo build --release --bin relay --example bench_runner --quiet

echo "[relay] Running benchmark suite..."
./target/release/examples/bench_runner "$OUT_FILE" ./target/release/relay
