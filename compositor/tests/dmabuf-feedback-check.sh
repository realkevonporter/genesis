#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# dmabuf-feedback-check.sh — the HDMI/MacBook unit-test check.
#
# Runs the unit tests CI otherwise never runs (`cargo test` is not
# a CI step): the dmabuf-feedback intersection (HDMI defect 1 —
# clients allocate buffers every renderer can import), the frame
# pacing decisions (never render over an outstanding flip;
# watchdog wait vs recovery), the renderer policy (nouveau never
# gets GLES), the rounded-shader format fallback, and the
# frame-callback release decision (a mapped window in an
# unrefreshed space must still release on the primary - the
# frozen-apps regression). The nested checks
# run unchanged as the regression gate — these paths live
# in the DRM standalone backend, so nested mode cannot observe
# them; the MacBook/GF65 re-test is the on-device proof.
#
# Usage (from the repo root):
#   compositor/tests/dmabuf-feedback-check.sh
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"
cargo test --locked dmabuf_feedback
cargo test --locked frame_pacing
cargo test --locked recovery_backoff
cargo test --locked renderer_policy
cargo test --locked rounded_shader
cargo test --locked shader_fades
cargo test --locked rounded_color_frag
cargo test --locked frame_callback
echo "DMABUF FEEDBACK CHECK: PASS"
