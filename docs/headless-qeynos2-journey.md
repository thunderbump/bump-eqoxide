# Qeynos2 journey with the headless CLI

This staged example uses the dry route in the [native Qeynos2 map fixture](../crates/eqoxide-headless/tests/native_qeynos_route.rs).
Use a disposable character in the ordinary spawn room, native zone maps, and a mode-0600
account file containing `{"username":"…","password":"…"}`. Set `CTL` to the
`eqoxide-headless-ctl` binary beside `eqoxide-headless` after running `scripts/build-headless`.
The shell examples use `jq` and Bash.

Each stage waits with `ctl wait` ([Waiting for a predicate](headless-player.md#waiting-for-a-predicate))
until its result is decided, and stops the script on any result but `satisfied`. A `timeout`,
`impossible` or `gap` does not establish a command failure: inspect the saved receipt and events
before continuing. Issuing the same operation under a fresh command ID would start a new action.

`wait_on RECEIPT PREDICATE` waits on a predicate written as a jq program in which `$id` is the
receipt's command ID. It passes the receipt's `event_cursor` as `$after`, so an event leaf sees
every event after the command's admission event. `wait_state PREDICATE` waits on plain JSON. State
leaves are level-triggered, so each one below waits for a condition that persists once reached.

```bash
set -euo pipefail

run=$("$CTL" launch --account "$ACCOUNT" --login "$LOGIN_HOST_PORT" \
  --world-port "$WORLD_PORT" --world-name "$WORLD_NAME" --world-host "$WORLD_HOST" \
  --character "$CHARACTER" --maps "$MAPS")
dir=$(jq -er .dir <<<"$run")

submit() {
  "$CTL" command --dir "$dir" "$@"
}

wait_state() {
  "$CTL" wait --dir "$dir" "$1" --timeout-ms "${2:-30000}" | jq -e '.result == "satisfied"'
}

wait_on() {
  local predicate
  predicate=$(jq -nc --arg id "$(jq -er .id <<<"$1")" --arg after "$(jq -er .event_cursor <<<"$1")" \
    --argjson npc "${NPC_ID:-0}" "$2")
  wait_state "$predicate" "${3:-30000}"
}

wait_state '{"all":[{"state":{"pointer":"/phase","eq":"ready"}},{"state":{"pointer":"/zone/name","eq":"qeynos2"}},{"state":{"pointer":"/self/on_ground","eq":true}},{"state":{"pointer":"/self/in_water","eq":false}}]}'
```

## Motion and facing

Each leg waits for its own completion. Another completion `result`, such as `blocked` or
`timeout`, makes the wait `impossible` at once.

```bash
waypoint=$(submit goto '{"x":296,"y":329,"timeout_ms":8000}')
wait_on "$waypoint" '{"command":$id,"completed":true,"result":"arrived"}'
waypoint=$(submit goto '{"x":270,"y":329,"timeout_ms":8000}')
wait_on "$waypoint" '{"command":$id,"completed":true,"result":"arrived"}'
waypoint=$(submit goto '{"x":270,"y":366,"timeout_ms":8000}')
wait_on "$waypoint" '{"command":$id,"completed":true,"result":"arrived"}'
waypoint=$(submit goto '{"x":340,"y":366,"timeout_ms":8000}')
wait_on "$waypoint" '{"command":$id,"completed":true,"result":"arrived"}'
facing=$(submit face '{"heading":90}')
wait_on "$facing" '{"command":$id,"completed":true,"result":"heading_sent"}'
```

On clear ground, the same wait checks the end of a short manual movement lease.

```bash
movement=$(submit move_for '{"east":-1,"north":0,"duration_ms":100}')
wait_on "$movement" '{"command":$id,"completed":true,"result":"expired"}'
```

## Target, attack, and posture

Read the nearby roster and set `NPC_ID` to a disposable test NPC in melee range. A target
command has no server receipt: it settles `unknown`, so the wait asks for any terminal status
together with the published target.

```bash
"$CTL" state --dir "$dir" | jq '.nearby.entities[] | select(.npc and (.dead | not))'
target=$(submit target "$(jq -nc --argjson id "$NPC_ID" '{entity_id:$id}')")
wait_on "$target" '{"all":[{"command":$id,"terminal":true},{"state":{"pointer":"/self/target_id","eq":$npc}}]}'
```

The original attack can end `confirmed` or `unknown`; an `unknown` attack supplies no evidence
of a swing. The renewal is applied locally while the attack is on. The lease expiry is an event,
so the wait sees it even if it arrived before the wait started, as long as it came after the
renewal was admitted.

```bash
attack=$(submit attack '{"lease_ms":5000}')
wait_state '{"state":{"pointer":"/self/attack_on","eq":true}}'
renewal=$(submit attack '{"lease_ms":500}')
wait_on "$renewal" '{"command":$id,"status":["applied_local"]}'
wait_on "$renewal" '{"event":{"kind":"attack_lease_expired"},"after":$after}'
wait_state '{"state":{"pointer":"/self/attack_on","eq":false}}'
off=$(submit attack_off)
wait_on "$off" '{"command":$id,"terminal":true}'
sit=$(submit sit)
wait_on "$sit" '{"all":[{"command":$id,"terminal":true},{"state":{"pointer":"/self/sitting","eq":true}}]}'
stand=$(submit stand)
wait_on "$stand" '{"all":[{"command":$id,"terminal":true},{"state":{"pointer":"/self/sitting","eq":false}}]}'
```

## Camp

Camp starts the ordinary camp timer. `wait-exit` blocks for the supervisor's local A6 record
and verifies that the client exited for the camp command.

```bash
camp=$(submit camp)
camp_id=$(jq -er .id <<<"$camp")
"$CTL" wait-exit --dir "$dir" --timeout-ms 45000 |
  jq -e --arg id "$camp_id" '.status == "camped" and .command_id == $id'
```

Use `stop` in place of camp to request immediate logout by SIGTERM.

See the [terminal outcomes reference](headless-player.md#terminal-outcomes-by-operation)
for the operation rules and the [census](../crates/eqoxide-headless/src/runtime_census_tests.rs)
for fixture packet counts.
