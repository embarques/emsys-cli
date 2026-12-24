#!/usr/bin/env bash
set -euo pipefail
bin_dir=${BINDIR:-${PREFIX:-/usr/local}/bin}
sudo_command=${SUDO-sudo}
while [ "$#" -gt 0 ]; do
  case "$1" in
    --bin-dir)
      [ "$#" -ge 2 ] && [ -n "$2" ] || { echo '--bin-dir requires a directory' >&2; exit 2; }
      bin_dir=$2
      shift 2
      ;;
    -h|--help)
      echo 'Usage: ./scripts/install.sh [--bin-dir /usr/local/bin]'
      exit 0
      ;;
    *) echo "Unknown option: $1" >&2; exit 2 ;;
  esac
done
repo_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
host=$(rustc -vV | sed -n 's/^host: //p')
[ -n "$host" ] || { echo 'Could not determine the Rust host target' >&2; exit 1; }
exe_suffix=
case "$host" in *windows*) exe_suffix=.exe ;; esac
build_dir=${CARGO_TARGET_DIR:-"$repo_dir/target"}
cargo build --manifest-path "$repo_dir/Cargo.toml" --release --locked --target "$host" --target-dir "$build_dir"
binary="$build_dir/$host/release/emsys-cli$exe_suffix"
if install -d "$bin_dir" 2>/dev/null && install -m 755 "$binary" "$bin_dir/emsys-cli$exe_suffix" 2>/dev/null; then
  :
else
  [ -n "$sudo_command" ] && command -v "$sudo_command" >/dev/null || { echo 'Choose a writable --bin-dir or install with administrator privileges' >&2; exit 1; }
  "$sudo_command" install -d "$bin_dir"
  "$sudo_command" install -m 755 "$binary" "$bin_dir/emsys-cli$exe_suffix"
fi
printf 'Installed %s\nAdd this directory to PATH: %s\n' "$bin_dir/emsys-cli$exe_suffix" "$bin_dir"
