#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# dmabuf-feedback-check.sh — the dmabuf-feedback check (HDMI defect 1).
#
# Runs the dmabuf-feedback unit tests in the compositor: the
# intersection of all claimed devices' dmabuf formats (the feedback
# clients allocate against), the Linear-only fallback for an empty
# intersection, and the single-device identity. CI never runs `cargo
# test` otherwise, so this script is the CI gate for the intersection
# logic. The nested checks run unchanged as the regression gate — the
# feedback is built only in the DRM standalone path, so nested mode
# cannot observe it; the GF65 re-test (apps visible on the TV in
# mirror and extend) is the on-device proof.
#
# Usage (from the repo root):
#   compositor/tests/dmabuf-feedback-check.sh
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"
cargo test --locked dmabuf_feedback
echo "DMABUF FEEDBACK CHECK: PASS"
