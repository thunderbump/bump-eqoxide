# Sourced by build-headless and check-headless-crates to pick their writable directories.
#
# Sets:
#   cache_dir     build output and run logs (EQOXIDE_CHECK_CACHE, default: the shared checks cache)
#   cargo_home    downloaded crates, shared by every cache_dir (EQOXIDE_CARGO_HOME, default: the
#                 shared checks cache's cargo/, which existing installs have already populated).
#                 Cargo's automatic cache cleaning is disabled in the containers so an online
#                 run cannot prune crates that older commits need offline.
#   remove_target 1 when cache_dir is a private cache whose target/ is deleted on exit;
#                 the shared default cache keeps its target/ so builds stay incremental.
#                 EQOXIDE_KEEP_TARGET=1 keeps a private cache's target/ as well.
# A private cache is also locked for the whole run, so two runs sharing one cannot delete
# each other's build output.
umask 077
eqoxide_cache_root=${XDG_CACHE_HOME:-$HOME/.cache}/bump-eqoxide  # paths below are under $XDG_CACHE_HOME when set

# Prints the canonical path of a writable directory, or exits 2. Called in $(...), where
# errexit does not apply, so every step checks its own result.
eqoxide_dedicated_dir() {
  local dir
  mkdir -p -- "$1" || { echo "Cannot create cache directory: $1" >&2; exit 2; }
  dir=$(cd -- "$1" && pwd -P) || { echo "Cannot enter cache directory: $1" >&2; exit 2; }
  if [[ -z "$dir" || ! -d "$dir" || ! -w "$dir" || "$dir" == / || "$dir" == "$HOME" || "$dir" == "$repo_dir" ]]; then
    echo "Use a dedicated, writable build-cache directory: $1" >&2
    exit 2
  fi
  # A source checkout is never a cache: its target/ could be deleted on exit.
  if [[ -e "$dir/Cargo.toml" || -e "$dir/.git" ]]; then
    echo "Refusing a source checkout as a build-cache directory: $dir" >&2
    exit 2
  fi
  # Docker's --mount syntax cannot carry commas in a path.
  if [[ "$dir" == *,* ]]; then
    echo "Build-cache paths cannot contain commas: $dir" >&2
    exit 2
  fi
  printf '%s\n' "$dir"
}

default_cache_dir=$(eqoxide_dedicated_dir "$eqoxide_cache_root/checks")
cache_dir=$(eqoxide_dedicated_dir "${EQOXIDE_CHECK_CACHE:-$default_cache_dir}")
cargo_home=$(eqoxide_dedicated_dir "${EQOXIDE_CARGO_HOME:-$default_cache_dir/cargo}")
remove_target=0
if [[ "$cache_dir" != "$default_cache_dir" && "${EQOXIDE_KEEP_TARGET:-0}" != 1 ]]; then
  remove_target=1
fi
if ((remove_target)); then
  exec {eqoxide_lock_fd}>"$cache_dir/.lock"
  if ! flock -n "$eqoxide_lock_fd"; then
    echo "Waiting for another run using $cache_dir to finish." >&2
    flock "$eqoxide_lock_fd"
  fi
fi

# eqoxide_remove_target_if_stopped <cidfile> <path>...
# Deletes the given build paths only once the container recorded in <cidfile> provably no
# longer exists (Docker reachable and reports no such container). Otherwise keeps them.
eqoxide_remove_target_if_stopped() {
  local cidfile=$1 cid remaining
  shift
  ((remove_target)) || return 0
  if [[ -s "$cidfile" ]]; then
    cid=$(<"$cidfile")
    # --rm removal finishes shortly after the container exits, so allow it a few seconds.
    for _ in {1..15}; do
      remaining=$(docker ps -aq --no-trunc --filter "id=$cid" 2>/dev/null) || remaining=unreachable
      [[ -z "$remaining" ]] && break
      sleep 1
    done
    if [[ -n "$remaining" ]]; then
      echo "Build container may still exist; keeping ${*}." >&2
      return 1
    fi
  fi
  rm -rf -- "$@"
}
