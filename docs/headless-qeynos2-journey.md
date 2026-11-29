# Qeynos2 journey with the headless CLI

This example uses the dry route in the [native Qeynos2 map fixture](../crates/eqoxide-headless/tests/native_qeynos_route.rs).
Use a disposable character in the ordinary spawn room with native zone maps and a mode-0600
account file containing `{"username":"…","password":"…"}`. Set `CTL` to the
`eqoxide-headless-ctl` binary beside `eqoxide-headless` after running `scripts/build-headless`.
The shell examples use `jq` and Bash.

```bash
set -euo pipefail

run=$("$CTL" launch --account "$ACCOUNT" --login "$LOGIN_HOST_PORT" \
  --world-port "$WORLD_PORT" --world-name "$WORLD_NAME" --world-host "$WORLD_HOST" \
  --character "$CHARACTER" --maps "$MAPS")
dir=$(jq -er .dir <<<"$run")

command_id() {
  "$CTL" command --dir "$dir" "$@" | jq -er .id
}

await() {
  "$CTL" wait --dir "$dir" "$1" --timeout-ms "${2:-10000}" |
    jq -e 'if .result == "satisfied" then . else error(.result + ": " + (.detail // "")) end'
}

completed() {
  await "$(jq -nc --arg id "$1" --arg result "$2" \
    '{command:$id,completed:true,result:$result}')"
}

status_is() {
  await "$(jq -nc --arg id "$1" --arg status "$2" '{command:$id,status:[$status]}')"
}

await '{"all":[
  {"state":{"pointer":"/phase","eq":"ready"}},
  {"state":{"pointer":"/zone/name","eq":"qeynos2"}},
  {"state":{"pointer":"/self/on_ground","eq":true}},
  {"state":{"pointer":"/self/in_water","eq":false}}
]}' >/dev/null
```

The census checks idle traffic, motion, facing, jump and landing, targeting, attack renewal and
expiry, posture changes and camp. It also injects zone changes, death and obstructed movement
through fixtures. The following steps use the dry route and an observed nearby NPC. The
[census](../crates/eqoxide-headless/src/runtime_census_tests.rs) pins the packet counts for
the injected cases.

```bash
completed "$(command_id goto '{"x":296,"y":329,"timeout_ms":8000}')" arrived >/dev/null
completed "$(command_id goto '{"x":270,"y":329,"timeout_ms":8000}')" arrived >/dev/null
completed "$(command_id goto '{"x":270,"y":366,"timeout_ms":8000}')" arrived >/dev/null
completed "$(command_id goto '{"x":340,"y":366,"timeout_ms":8000}')" arrived >/dev/null
completed "$(command_id face '{"heading":90}')" heading_sent >/dev/null

# On clear ground, exercise a short manual movement lease.
completed "$(command_id move_for '{"east":-1,"north":0,"duration_ms":100}')" expired >/dev/null

# Take a fresh look at received NPCs and select a disposable test target in melee range.
"$CTL" state --dir "$dir" | jq '.nearby.entities[] | select(.npc and (.dead | not))'
```

Set `NPC_ID` to the selected entity's ID before running the attack phase.

```bash
target=$(command_id target "$(jq -nc --argjson id "$NPC_ID" '{entity_id:$id}')")
await "$(jq -nc --arg id "$target" --argjson npc "$NPC_ID" '{all:[
  {command:$id,status:["unknown"]},
  {state:{pointer:"/self/target_id",eq:$npc}}
]}')" >/dev/null

attack=$(command_id attack '{"lease_ms":5000}')
await '{"state":{"pointer":"/self/attack_on","eq":true}}' >/dev/null
status_is "$(command_id attack '{"lease_ms":500}')" applied_local >/dev/null
await "$(jq -nc --arg id "$attack" '{all:[
  {command:$id,status:["confirmed","unknown"]},
  {state:{pointer:"/self/attack_on",eq:false}}
]}')" >/dev/null
status_is "$(command_id attack_off)" applied_local >/dev/null

command_id sit >/dev/null
await '{"state":{"pointer":"/self/sitting","eq":true}}' >/dev/null
command_id stand >/dev/null
await '{"state":{"pointer":"/self/sitting","eq":false}}' >/dev/null
```

Camp starts the ordinary camp timer. Wait for the supervisor's A6 exit record and check that
it names the camp command.

```bash
camp_id=$(command_id camp)
"$CTL" wait-exit --dir "$dir" --timeout-ms 45000 |
  jq -e --arg id "$camp_id" '.status == "camped" and .command_id == $id'
```

To end the fixture immediately, use `stop` in place of `camp`. The client handles SIGTERM as
a normal logout.

A successful command PUT records admission. Use a completion wait for motion, a status wait
for a particular receipt status, or a state wait for an observed effect such as posture.
`target` has no server receipt, so the example requires both the documented `unknown` status
and the published target ID. An `unknown` attack alone supplies no evidence of a swing.
See [terminal outcomes](headless-player.md#terminal-outcomes-by-operation) for the operation rules.
