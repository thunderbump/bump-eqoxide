# Qeynos2 journey with the headless CLI

This staged example uses the dry route in the [native Qeynos2 map fixture](../crates/eqoxide-headless/tests/native_qeynos_route.rs).
Use a disposable character in the ordinary spawn room, native zone maps, and a mode-0600
account file containing `{"username":"…","password":"…"}`. Set `CTL` to the
`eqoxide-headless-ctl` binary beside `eqoxide-headless` after running `scripts/build-headless`.
The shell examples use `jq` and Bash.

Run each stage only after confirming the previous result. Predicate waits are deferred to
central-6ly1.14. An event long-poll can return a page as soon as any event arrives, so a page
without the desired event leaves the result unknown. It does not establish a command failure.

```bash
set -euo pipefail

run=$("$CTL" launch --account "$ACCOUNT" --login "$LOGIN_HOST_PORT" \
  --world-port "$WORLD_PORT" --world-name "$WORLD_NAME" --world-host "$WORLD_HOST" \
  --character "$CHARACTER" --maps "$MAPS")
dir=$(jq -er .dir <<<"$run")

submit() {
  "$CTL" command --dir "$dir" "$@"
}

events_after() {
  local cursor
  cursor=$(jq -er .event_cursor <<<"$1")
  "$CTL" events --dir "$dir" --after "$cursor" --wait 10
}

observe_completion() {
  local id
  id=$(jq -er .id <<<"$1")
  events_after "$1" | jq -e --arg id "$id" --arg result "$2" '
    select(.gap == false) | .events[].event |
    select(.kind == "command_completed" and .command_id == $id and .completion.result == $result)'
}

"$CTL" state --dir "$dir" | jq -e '
  .phase == "ready" and .zone.name == "qeynos2" and
  .self.on_ground and (.self.in_water == false)'
```

## Motion and facing

Each observation below fetches one event page from the command's admission cursor. Continue
only when the page shows the expected completion. If the observation has no match or reports
a gap, stop this sequence. Inspect the saved receipt and events before continuing with the next
leg. Issuing the same operation under a fresh command ID would start a new action.

```bash
waypoint=$(submit goto '{"x":296,"y":329,"timeout_ms":8000}')
observe_completion "$waypoint" arrived
waypoint=$(submit goto '{"x":270,"y":329,"timeout_ms":8000}')
observe_completion "$waypoint" arrived
waypoint=$(submit goto '{"x":270,"y":366,"timeout_ms":8000}')
observe_completion "$waypoint" arrived
waypoint=$(submit goto '{"x":340,"y":366,"timeout_ms":8000}')
observe_completion "$waypoint" arrived
facing=$(submit face '{"heading":90}')
observe_completion "$facing" heading_sent
```

On clear ground, the same observation can check the end of a short manual movement lease.

```bash
movement=$(submit move_for '{"east":-1,"north":0,"duration_ms":100}')
observe_completion "$movement" expired
```

## Target, attack, and posture

Read the nearby roster and set `NPC_ID` to a disposable test NPC in melee range.

```bash
"$CTL" state --dir "$dir" | jq '.nearby.entities[] | select(.npc and (.dead | not))'
target=$(submit target "$(jq -nc --argjson id "$NPC_ID" '{entity_id:$id}')")
events_after "$target"
"$CTL" state --dir "$dir" | jq -e --argjson npc "$NPC_ID" '.self.target_id == $npc'
```

Confirm the target receipt reached its documented `unknown` outcome and the state snapshot
shows the expected target before starting an attack. A target command has no server receipt.
Run the renewal only while the original attack is still on. The state reads below are point
observations, so issue each operation only when its prerequisite is visible.

```bash
attack=$(submit attack '{"lease_ms":5000}')
"$CTL" state --dir "$dir" | jq -e '.self.attack_on == true'
renewal=$(submit attack '{"lease_ms":500}')
events_after "$renewal"
```

Check that the renewal reached `applied_local`. The original attack can end `confirmed` or
`unknown`. An `unknown` attack supplies no evidence of a swing. Once a state read after
expiry shows `attack_on: false`, exercise explicit attack-off and the posture changes.
Check the receipt event after attack-off and the state after each posture change before proceeding.

```bash
"$CTL" state --dir "$dir" | jq -e '.self.attack_on == false'
off=$(submit attack_off)
events_after "$off"
submit sit
"$CTL" state --dir "$dir" | jq -e '.self.sitting == true'
submit stand
"$CTL" state --dir "$dir" | jq -e '.self.sitting == false'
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

## Steps that still need predicate waits

An unattended version still needs central-6ly1.14 to wait across unrelated event pages for
each goto arrival, facing completion, and movement lease expiry. It also needs a predicate
wait for target settlement plus published target state, attack-on before renewal, renewal
and attack-off receipt settlement, attack lease expiry, and the sit/stand state transitions.
The initial post-launch state can be checked once. Waiting for that ready, dry, grounded
Qeynos2 condition to become true would also require a predicate wait. Camp can already be
verified end to end with `wait-exit`.

See the [terminal outcomes reference](headless-player.md#terminal-outcomes-by-operation)
for the operation rules and the [census](../crates/eqoxide-headless/src/runtime_census_tests.rs)
for fixture packet counts.
