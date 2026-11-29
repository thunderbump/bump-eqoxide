# Sourced by build-headless and check-headless-crates to pick their writable directories.
#
# Sets:
#   cache_dir     build output and run logs (EQOXIDE_CHECK_CACHE, default: the shared checks cache)
#   cargo_home    downloaded crates, shared by every cache_dir (EQOXIDE_CARGO_HOME)
#   remove_target 1 when cache_dir is a private cache whose target/ is deleted on exit;
#                 the shared default cache keeps its target/ so builds stay incremental.
#                 EQOXIDE_KEEP_TARGET=1 keeps a private cache's target/ as well.
eqoxide_cache_root=${XDG_CACHE_HOME:-$HOME/.cache}/bump-eqoxide

eqoxide_dedicated_dir() {
  local dir
  mkdir -p -- "$1"
  dir=$(cd -- "$1" && pwd -P)
  if [[ "$dir" == / || "$dir" == "$HOME" || "$dir" == "$repo_dir" ]]; then
    echo 'Use a dedicated build-cache directory.' >&2
    exit 2
  fi
  printf '%s\n' "$dir"
}

default_cache_dir=$(eqoxide_dedicated_dir "$eqoxide_cache_root/checks")
cache_dir=$(eqoxide_dedicated_dir "${EQOXIDE_CHECK_CACHE:-$default_cache_dir}")
cargo_home=$(eqoxide_dedicated_dir "${EQOXIDE_CARGO_HOME:-$eqoxide_cache_root/cargo-home}")
remove_target=0
if [[ "$cache_dir" != "$default_cache_dir" && "${EQOXIDE_KEEP_TARGET:-0}" != 1 ]]; then
  remove_target=1
fi
