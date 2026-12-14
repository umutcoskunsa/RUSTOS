#!/bin/bash
# Headless QEMU boot test. See tools/smoke_test.py.
cd "$(dirname "$0")/.." && exec python3 tools/smoke_test.py "$@"
