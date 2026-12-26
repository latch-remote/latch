#!/usr/bin/env bash
set -euo pipefail
# One command: built separately, the relay compiles its own copies of serde,
# rustls and other shared dependencies with fewer features.
cargo build --locked -j 4 \
  -p latch-engine --example serve \
  -p latch-stream --example view \
  -p latch-relay --bin latch-relay
bash scripts/audit-native.sh
