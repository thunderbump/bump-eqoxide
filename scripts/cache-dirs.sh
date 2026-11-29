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
# Every private cache (with or without EQOXIDE_KEEP_TARGET) is locked for the whole run, so two
# runs sharing one cannot delete each other's build output.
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
if [[ "$cache_dir" == "$cargo_home" ]]; then
  echo "The build cache and the crate cache must be different directories: $cache_dir" >&2
  exit 2
fi
remove_target=0
if [[ "$cache_dir" != "$default_cache_dir" && "${EQOXIDE_KEEP_TARGET:-0}" != 1 ]]; then
  remove_target=1
fi
# Every private cache is locked for the whole run, including EQOXIDE_KEEP_TARGET=1 runs, so a
# run that deletes target/ never overlaps another run using it. The shared default cache is not
# locked: it never deletes target/, and Cargo's own locks serialise builds there.
eqoxide_lock_fd=
if [[ "$cache_dir" != "$default_cache_dir" ]]; then
  exec {eqoxide_lock_fd}>"$cache_dir/.lock"
  if ! flock -n "$eqoxide_lock_fd"; then
    echo "Waiting for another run using $cache_dir to finish." >&2
    flock "$eqoxide_lock_fd"
  fi
fi

# eqoxide_unlocked <command...>: run a short Docker command without inheriting the lock, so a
# helper it spawns (such as a credential helper) cannot keep the cache locked. `docker run` is
# deliberately NOT run this way: its CLI keeps the lock while it lives, so if this script is
# killed mid-launch, another run waits for the orphaned CLI instead of deleting its target/.
eqoxide_unlocked() {
  if [[ -n "$eqoxide_lock_fd" ]]; then "$@" {eqoxide_lock_fd}>&-; else "$@"; fi
}

# Containers that use cache_dir are recorded in <cache>/.containers/<name> before launch and the
# record is removed only once Docker confirms that container no longer exists. A record left by
# an earlier run (for example when Docker was unreachable) keeps target/ until it is resolved.
eqoxide_containers_dir=$cache_dir/.containers
mkdir -p -- "$eqoxide_containers_dir"

# eqoxide_new_container <purpose>: sets container_name to a unique name and records it.
eqoxide_new_container() {
  container_name="bump-eqoxide-$1-$(id -u)-$$-$(od -An -N4 -tx4 /dev/urandom | tr -d ' ')"
  : >"$eqoxide_containers_dir/$container_name"
}

# eqoxide_stop_container: stops this run's container if it still exists (best effort).
eqoxide_stop_container() {
  [[ -n "${container_name:-}" ]] || return 0
  eqoxide_unlocked docker stop --time 10 "$container_name" >/dev/null 2>&1 || true
}

# eqoxide_resolve_containers <record>...: drops records whose containers are gone (allowing a few
# seconds for --rm removal); returns 1 if any may still exist, Docker is unreachable, or a record
# cannot be removed.
eqoxide_resolve_containers() {
  local record name remaining unresolved=0
  for record in "$@"; do
    [[ -e "$record" ]] || continue
    name=${record##*/}
    for _ in {1..15}; do
      remaining=$(eqoxide_unlocked docker ps -aq --filter "name=^/${name}\$" 2>/dev/null) || remaining=unreachable
      [[ -z "$remaining" ]] && break
      sleep 1
    done
    if [[ -n "$remaining" ]] || ! rm -f -- "$record"; then unresolved=1; fi
  done
  return "$unresolved"
}

# eqoxide_cleanup <path>...: on exit. When target/ is kept, only this run's record is resolved,
# best effort, and never changes the exit status (other runs may share the default cache).
# When a private cache's target/ is to be deleted, every record must resolve first, including
# records an earlier run left behind; otherwise the paths are kept and this returns 1.
eqoxide_cleanup() {
  if ! ((remove_target)); then
    eqoxide_resolve_containers "$eqoxide_containers_dir/${container_name:-none}" || true
    return 0
  fi
  if ! eqoxide_resolve_containers "$eqoxide_containers_dir"/*; then
    echo "A build container may still exist; keeping ${*}." >&2
    return 1
  fi
  rm -rf -- "$@"
}
