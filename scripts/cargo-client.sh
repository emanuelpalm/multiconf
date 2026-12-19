#!/usr/bin/env bash
set -euo pipefail

# Runs Cargo inside ./client, automatically selecting Clang 21+ on Linux
# (required by webrtc-sys / libwebrtc) unless CC/CXX are already set.

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

detect_linux_clang() {
  if [[ -n "${CC:-}" && -n "${CXX:-}" ]]; then
    return 0
  fi

  local candidate major cxx
  for candidate in clang-23 clang-22 clang-21 clang; do
    if command -v "$candidate" >/dev/null 2>&1; then
      major="$("$candidate" --version 2>/dev/null | sed -nE 's/.*version ([0-9]+)\..*/\1/p' | head -n 1)"
      if [[ -n "$major" && "$major" -ge 21 ]]; then
        if [[ "$candidate" == "clang" ]]; then
          cxx="clang++"
        else
          cxx="${candidate/clang/clang++}"
        fi
        if command -v "$cxx" >/dev/null 2>&1; then
          export CC="$candidate"
          export CXX="$cxx"
          return 0
        fi
      fi
    fi
  done

  echo "error: libwebrtc (webrtc-sys) requires Clang 21+ on Linux, but none was found." >&2
  echo "Install clang-21 from https://apt.llvm.org/ or export CC/CXX explicitly." >&2
  exit 1
}

if [[ "$(uname -s)" == "Linux" ]]; then
  detect_linux_clang
fi

cd "$ROOT_DIR/client"
exec cargo "$@"
