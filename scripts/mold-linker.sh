#!/usr/bin/env bash
set -euo pipefail

exec mold -run cc "$@"
