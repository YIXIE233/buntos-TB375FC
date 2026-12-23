#!/bin/bash
# SPDX-FileCopyrightText: 2026 buntOS contributors
# SPDX-License-Identifier: GPL-3.0-or-later
#
# Prints the compiler flags for the CPU in BUNTOS_CPU. Without BUNTOS_CPU it prints nothing, and the build stays
# plain armv8-a as before. Read by bsp/lenovo-tb375fc/mesa/build.sh (C) and tools/image/stage.sh (Rust).
# Usage: tools/image/cpu-flags.sh c|rust
#   BUNTOS_CPU=mt6897   4x Cortex-A715 and 4x Cortex-A510: armv9-a without SVE
#
# Why not plain -march=armv9-a or -mcpu=cortex-a715:
# - GCC and Clang then use SVE2. SVE is only 128 bits wide here, the same as NEON, and it needs the kernel's support
#   (arm64.nosve turns it off). The Mesa build also runs programs that it has just built, and a build machine without
#   SVE (a VM on an Apple Silicon Mac) then stops with SIGILL. cargo does the same with build scripts.
# - -mcpu and target-cpu for these cores also turn on BF16, which the kernel hides on this Cortex-A510 (r1p1, erratum
#   2658417), and MTE, which our command line turns off.
# Rust gets a list of stable feature names: +v9a is unstable, and rustc has no stable option that only tunes for a CPU.
set -euo pipefail

cpu=${BUNTOS_CPU:-}
case $cpu:${1:-} in
:c | :rust) ;;
mt6897:c) echo "-march=armv9-a+nosve -mtune=cortex-a715" ;;
mt6897:rust) echo "-C target-feature=+lse,+rcpc,+dotprod,+fp16,+fhm,+rdm,+crc,+fcma,+jsconv,+frintts,+flagm" ;;
*:c | *:rust)
	echo "cpu-flags.sh: unknown BUNTOS_CPU: $cpu (known: mt6897)" >&2
	exit 1
	;;
*)
	echo "usage: tools/image/cpu-flags.sh c|rust" >&2
	exit 1
	;;
esac
