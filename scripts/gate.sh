#!/bin/sh
# Full local gate: fmt, clippy, tests. Used inside the Docker build container
# (the container's rustup home is not persisted, so the components are added each run).
set -e
rustup component add rustfmt clippy
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-targets
