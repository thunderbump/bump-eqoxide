# CPU player candidate

`eqoxide-headless` connects through the ordinary RoF2 login, world, character creation and zone
protocol. It runs the same physical controller as the graphical application on a 20ms CPU clock.
It loads native EQEmu `.map` v2 and `.wtr` v1/v2 files; it needs no display, GPU, textures, display
models, asset service or game string/spell files. Upstream source baseline is
`4bf520f2151976177a757428628995b33a3a3ee9`; the preparation appendix and check script are retained.

This is a candidate for staging qualification. Build and synthetic tests do not prove live play.
The authoritative selection and live results belong to the Operations project; this file documents
the executable and wire format.

## Build and launch

Run `scripts/build-headless` from this checkout. Its pinned Rust container uses the existing
locked dependency cache; `--online` permits missing dependencies to download. The output prints
`HEADLESS_BINARY=...`. Native Rust builds can use `cargo build -p eqoxide-headless --locked` after
disabling this repository's optional sccache/mold configuration if those tools are unavailable.
`scripts/check-headless-crates` runs the CPU tests without connecting a player.

Launch `eqoxide-headless --profile /absolute/private-profile.json`. The profile must be a regular
file with no group/other permissions, at most 64KiB. Invalid JSON errors never echo its contents.
Keep the real account password and control token outside this repository. The required JSON shape:

```json
{
  "login": {
    "login_host": "192.168.1.230", "login_port": 5999, "world_port": 9000,
    "username": "eqoxidepoc", "password": "PRIVATE",
    "character_name": "Eqoxidepoc",
    "character_create": {
      "race": 1, "class": 7, "gender": 0, "deity": 396, "start_zone": 2,
      "str": 80, "sta": 80, "agi": 105, "dex": 85, "wis": 75, "int": 75, "cha": 75
    }
  },
  "expected_world": { "name": "Bump Staging", "host": "192.168.1.220" },
  "api_port": 0,
  "control_token": "PRIVATE-GENERATED-TOKEN-AT-LEAST-32-CHARACTERS",
  "maps_dir": "/private/native-maps"
}
```

`character_create` is optional if the named character exists. When absent, creation is refused;
when present, ordinary server name/combination/stat validation still applies. Cosmetics `face`,
`hairstyle`, `haircolor`, `beard`, `beardcolor`, `eyecolor1`, `eyecolor2` default to zero.
The example is the selected ordinary human monk combination on staging, not a general creation preset.

The listener binds to loopback before login. Set `api_port` to 0 to let the OS choose the port.
World selection requires exactly one advertised entry matching both name and host. Login is
attempted once. The optional `ready_timeout_ms` must be positive. It starts at bind and defaults to 120000.

Read the process's stdout for the launcher protocol. Each record is one line. Logs go to stderr,
with filtering controlled by `RUST_LOG`.

- `API_PORT=18765` reports the bound port as soon as it is available.
- `EQOXIDE_READY {"api_port":18765,"session":"123-456","zone_epoch":1}` appears once, when the
  host first becomes Ready and opens admission. Use the reported session and epoch for commands.
- `EQOXIDE_EXIT {"status":"camped","reason":null,"command_id":"camp-1","observed":"camp_timer_completed_logout_sent","clock_ms":31432}`
  is the last line. It records the outcome even when there is no HTTP session left to query.

SIGINT, SIGTERM and SIGHUP request normal logout. SIGTERM is the fast logout for disposable
fixtures. Before the first Ready, a signal ends startup with `signal_logout` and
`observed: "before_ready"`. A second signal during logout forces exit. The logout deadline is
8 seconds. If it expires, `logout_incomplete` carries `reason: "camp"` or `reason: "signal"`.
Zone geometry loads off the host loop, so a slow or blocked map read does not delay a signal or a
logout. The watchdog still reports the exit and stops the process if the host loop itself stalls.

`camp` starts the ordinary approximately 30-second camp before logout. Its command ID appears
in the `camped` exit record. `camp_timer_completed_logout_sent` means the client handed the logout
packet to the transport. RoF2 provides no logout acknowledgement.

A zone-entry failure before Ready is `login_failed` with `reason: "zone_entry"`. After Ready,
a failed zone change publishes `zone_failed`. If it loses the session, the client exits.
A server disconnect, GM kick or 15 seconds of link silence can also end the session.

A zone's geometry loads on its own thread while the host loop keeps running (see
[Geometry loading](#geometry-loading)). A load that has not returned within 60 seconds
(`MAP_LOAD_DEADLINE`) fails the zone the same way, with `reason: "map_load_timeout"`. So does a
zone change that finds 4 abandoned loads still blocked (`MAP_LOAD_OUTSTANDING_LIMIT`), at once:
- before Ready, the exit is `login_failed` with `reason: "map_load_timeout"`. This happens only
  when the load's deadline falls before the ready timeout (`ready_timeout_ms`, measured from bind).
  Otherwise `never_ready` comes first;
- after Ready, the host publishes `zone_failed` with `reason: "map_load_timeout"` and the exit is
  `session_lost` with `reason: "map_load_timeout"`.

The client exits at once in both cases and sends no logout, as for `internal_error`. After Ready,
the character therefore stays in the world until the server drops it; part A of central-6ly1.11
will send a logout first. A map read that is still blocked does not keep the process alive. The
timeout never cuts off a logout that has begun (signal or camp), never replaces a network outcome
already recorded, and never overwrites another exit decided at the same moment: those end the
session instead. Once the timeout has recorded, no logout starts: a camp's logout is refused, and a
signal prints the timeout's exit at once.

A load that panics, or whose thread cannot start, is `internal_error` at once, before or after
Ready. That includes a load abandoned by a zone change that crashes later. A load that fails with an error (an unreadable or invalid map) leaves `geometry` unavailable
with its reason, and the session stays not ready. Before Ready the ready timeout then ends it with
`never_ready`. After Ready nothing ends it until a signal, a camp or a network loss. This is a
known limit that part A of central-6ly1.11 removes.

| Exit code | Status |
| --- | --- |
| 0 | `camped`, `signal_logout` |
| 1 | `internal_error`, `network_panic` |
| 2 | `usage_error`, `profile_error` |
| 3 | `bind_failed` |
| 4 | `login_failed` |
| 5 | `session_lost` |
| 6 | `logout_incomplete`, `signal_forced` |
| 7 | `never_ready` |

### Timers

Every timer that can end a session or hold it not ready, and one count that acts like a timer.
Each is a named constant, except the two network-owner literals noted in the table.

| Timer | Code | Value | Starts | When it expires |
| --- | --- | --- | --- | --- |
| Network tick age | `READY_TICK_AGE_LIMIT_MS` (`runtime.rs`, `host_ready`) | 500 ms | The network owner's last gameplay tick | Not ready, so commands are fenced `not_ready`; readiness returns with the next tick |
| Link age | `READY_LINK_AGE_LIMIT_MS` (`runtime.rs`, `host_ready`) | 15 s | The last inbound datagram | Not ready, as above |
| Link silence | literal in `session_loss` (`eqoxide-net/src/gameplay.rs`) | 15 s | The last inbound datagram | `session_lost` with `reason: "link_silence"` |
| Ready timeout | `ready_timeout_ms` (profile), default `DEFAULT_READY_TIMEOUT_MS` (`profile.rs`) | 120 s | Bind | `never_ready`, unless the first Ready was announced |
| Login timeout | literal in `is_timed_out` (`eqoxide-net/src/login.rs`) | 120 s | The start of the login flow | `login_failed` |
| Zone-entry handshake | `ZONE_ENTRY_HANDSHAKE_DEADLINE` (`eqoxide-net/src/gameplay.rs`) | 30 s | The zone-in handshake | Before Ready, `login_failed` with `reason: "zone_entry"`. After Ready, `zone_failed`, then the session's loss |
| Map load | `MAP_LOAD_DEADLINE` (`runtime.rs`) | 60 s | The host starting a zone's geometry load | Before Ready, `login_failed` with `reason: "map_load_timeout"` (if the ready timeout has not already ended it). After Ready, `zone_failed` with the same reason, then `session_lost` with `reason: "map_load_timeout"`. Not while a logout runs |
| Blocked loads (a count, not a time) | `MAP_LOAD_OUTSTANDING_LIMIT` (`runtime.rs`) | 4 loads | Each load abandoned by a zone change, a rename or a failed zone entry while its map read is still blocked | At the 4th still blocked, the same as the map-load deadline, at once |

The map-load deadline and the blocked-load limit yield to a logout, under one lock: the
lifecycle's logout lock, which every logout start takes. If a logout (signal or camp) has begun,
the timeout does not record. If the timeout has recorded, no new logout starts, and the exit prints
at once. The timeout also never records once the network outcome is recorded (`Process::host_timeout`).
| Camp | `CAMP_DURATION` (`eqoxide-net/src/gameplay.rs`) | 30 s | The camp packet's send | Logout is handed to the transport, then `camped` |
| Logout deadline | `LOGOUT_DEADLINE` (`process.rs`) | 8 s | A signal's logout, or a camp's logout | `logout_incomplete` with `reason: "signal"` or `"camp"` |
| Emergency logout | `LOGOUT_DEADLINE` (`process.rs`) | 8 s | A network-owner panic | `network_panic` |

The host loop ticks every 20 ms. Each physics step counts at most 50 ms of a longer gap (design
A7). Command-level timers are separate: the 2 s claim deadline, a `move_for` lease, a goto's
`timeout_ms` and a wait's `timeout_ms`. Each ends one command, never the session.

## Local control CLI

`scripts/build-headless` builds `eqoxide-headless-ctl` beside `eqoxide-headless`. To start a
client against a local server, use the following command.

```bash
eqoxide-headless-ctl launch --account /private/account.json --login 127.0.0.1:5999 \
  --world-port 9000 --world-name "Local EQ" --world-host 127.0.0.1 \
  --character Fixture --maps /private/native-maps --dir /private/fixture-run
```

The account file must have mode 0600 and contain `username` and `password`. Pass
`--create JSON` to supply the optional character-creation object. An omitted `--dir` creates a
private temporary directory. A supplied directory must be new, or empty with mode 0700. The CLI
uses mode 0700 for the run and pending directories and 0600 for every file it creates. The
supervisor starts the sibling executable with `api_port: 0`. It checks the bound `API_PORT`
against `EQOXIDE_READY`, saves readiness in `ready.json`, and saves the final `EQOXIDE_EXIT`
record in `exit.json` and keeps client stderr in the private `client.stderr.log`. Launch prints the directory, bound port, session and initial zone epoch.
The default launch deadline is 180000 ms. `--timeout-ms` overrides it. On timeout, the
supervisor continues recording the run and the error includes its directory. If startup ends
with an A6 exit record, launch prints the record with an added `dir` field.
A password under eight characters is refused locally with exit code 2 and
`password_too_short`. Pass `--allow-short-password` to launch anyway. The launch
result includes `"allow_short_password":true` when that flag was supplied. Short
passwords can redact unrelated machine fields. Scripts using the flag must check
for `[redacted]` or the fallback markers below before parsing CLI output. Empty
and whitespace-only passwords exit 2 with `password_blank`, even with the flag.

Use `--dir DIR` on each of the following commands.

| Command | Output |
| --- | --- |
| `state` | Current player snapshot |
| `events --after CURSOR [--wait SECONDS]` | Event page, optionally long-polled |
| `packets [--after N] [--limit N] [--opcode NAME] [--command ID] [--raw 0\|1]` | Packet trace page |
| `command KIND [JSON] [--inventory-revision N] [--merchant-revision N]` | Command receipt with the admission event cursor |
| `command --resume ID` | Receipt for the exact saved command |
| `wait PREDICATE_JSON [--timeout-ms N]` | [Wait](#waiting-for-a-predicate) result. Defaults to 30000 ms, at most 120000 |
| `stop` | A6 exit record after SIGTERM, or the exit record for a child that already ended |
| `wait-exit [--timeout-ms N]` | A6 exit record, without sending a signal. Defaults to 45000 ms |

A new command reads the current session and zone epoch and adds a random 64-bit hex suffix to
the session to make its ID. Pass both revision flags for `buy` and `sell`, and the inventory
revision flag for `inventory_move`. Use the revisions from the state you used to choose the action.
The CLI saves the exact PUT body in `pending/ID.json` before sending. If the ID or
saved body contains a secret, the CLI exits 4 with `credential_in_command` before
saving or sending the PUT. The same check applies to `--resume`.
Up to three transport retries reuse the same ID and body, as does `--resume ID`. An API response
ends the retry. If the PUT cannot return a receipt because of a transport error, the error JSON
includes `id` and `resume`, an argument array such as `["--resume","ID"]`. Use the same ID after
an uncertain transaction.

`stop` checks both the recorded PID and its Linux process start time before signaling.
After SIGTERM it allows up to 10 seconds for the verified child to exit. Once the child exits,
or if it was already gone, it allows one more second for the supervisor's A6 record. `wait-exit` waits for the file through Linux filesystem notifications and
never signals the client. Its timeout exits 4 with `timed out waiting for the A6 exit record`.
The private run directory and all files stay on disk after stop, camp, and every other exit.
Remove the directory when you no longer need the run.

The CLI replaces the whole string value or object key with `[redacted]` wherever
the password or API token appears, including in paths, IDs, cursors, and codes. It
checks raw, JSON-escaped and percent-encoded forms. If that marker contains a
secret, the CLI uses `[hidden]` or an empty string so the marker itself stays
safe. The same rule applies to stdout, stderr and the CLI's retained records.
Numbers and booleans are never redacted: they are not derived from the credentials, so a password
that happens to spell one (such as `true`, or the digits of a numeric field) is not disclosed by it.
The username is not treated as a secret, although an exact username in a
diagnostic is masked. The private `profile.json` holds the login credentials and
API token by design. The private `client.stderr.log` contains the client's
unfiltered stderr and can also contain credentials.

If redaction removes metadata the CLI needs to operate, `process.json` uses a
numeric PID and start-time pair, and the supervisor can write numeric
`api-port.json` and `exit-code.json` sidecars.

`ctl wait` posts the predicate to `POST /v2/player/wait` once, with no transport retry, and
exits 0 for every result the route returns: check `result`, not the exit code. A predicate that
is not JSON, or a `--timeout-ms` outside 1-120000, exits 2 before any request. `ctl events
--wait` remains an event long-poll. `wait-exit` still waits for the supervisor's local exit
record.

Every public subcommand prints one JSON object. The CLI exits 0 for a successful API response.
Local usage errors exit 2, a gone process with no applicable
record exits 3, and API, transport or supervisor errors exit 4. When launch finds an exit
record before readiness, or stop or wait-exit finds one at any point, the record supplies the client's A6
code from the [exit status table](#build-and-launch). For example, an observed `session_lost`
exits 5 and an observed `never_ready` exits 7.

The [Qeynos2 journey](headless-qeynos2-journey.md) shows how to sequence commands and waits.

## HTTP control

Every route requires `Authorization: Bearer <control_token>`. There are no legacy mutation routes.
Read `GET /v2/player/state` first. Use its exact `session` and `zone_epoch` in each request:

```http
PUT /v2/player/commands/walk-1
Authorization: Bearer PRIVATE
Content-Type: application/json

{"session":"FROM-STATE","zone_epoch":1,"operation":{"kind":"move_for","east":1,"north":0,"duration_ms":300}}
```

Query `GET /v2/player/commands/walk-1`; repeat the identical PUT after losing a response.
An identical retry returns the retained result and never renews movement. A changed payload under
the same ID conflicts (409). A PUT response also carries `event_cursor`, the newest event cursor
once the command was recorded; pass it as `after` to wait for that command's events.

A command ID is never reusable in a session, including an ID refused at admission:
- The newest 65 536 terminal receipts that owe no completion are kept in full. A receipt that
  still owes a completion is never evicted (see [Completions](#completions)).
- An older ID answers GET and an identical PUT with 410 `command_id_expired` and its final
  `status` and `reason`. It never runs again. Its tombstone also keeps when it was admitted, when
  that status was set, and its completion's `result`, for a wait on it. At the existing session
  identity limit below (1 048 576), tombstones take about 48 MiB more than without waits, plus
  about 64 B of heap for each evicted command that had a completion (goto, face and motion
  commands do), so up to about 110 MiB in a session of nothing but such commands.
- A session issues at most 1 048 576 identities. Past that, a new ID gets 503
  `session_id_space_exhausted`. `stop` and `attack_off` each keep a reserve of 1024 more, then get
  503 `safety_reserve_exhausted`.
- A 503 consumes no identity, so the same ID can be retried.
- A refusal at admission returns 409 with the receipt and `"admitted": false`.
- A body sent without `Content-Type: application/json` is 415 and consumes nothing.
- A server's refusal of merchant open, buy, loot or move has reason `server_refused`. For
  `merchant_open` and `loot`, `detail` is client-written wording for the server's refusal code; no
  server reply carries text. A buy refused by an empty `OP_ShopEndConfirm`, and a move refused by a
  resync, have no `detail`.
- An awaited command's receipt can be visible shortly before state shows the inventory or merchant
  revision it changed: the network owner resolves the request before it publishes the new state.
  Applying the outcome forces a state publication. Before the next transaction, wait until state
  shows the changed revision (central-6ly1.7 will close this window).
- A fence before claim refuses the command. A fence after claim leaves its outcome unknown.
  The inventory table below explains when an unknown outcome requires a relog.
- A `Content-Type` of `application/json` or `application/*+json` is accepted.
- A malformed body consumes nothing and returns 422 `invalid_command_payload`. That covers a body
  that is not JSON, a payload of the wrong shape, and a unit operation such as `stop` with extra
  fields.
- While 64 or more receipts are live (non-terminal) or owe a completion, ordinary commands get
  503 `live_command_limit`: the 65th gets it, consumes no identity, and can be retried with the
  same ID once one of the 64 settles or completes. `stop` and `attack_off` are still admitted, and
  count toward the 64.
- Payloads compare as parsed JSON values, the same way before and after eviction: `-0.0` equals
  `0.0`, but `1` and `1.0` differ.

Do not retry an uncertain transaction under a new ID.

**Breaking state meaning.** `transactions_blocked_until_relog` is true only for a sent
inventory-changing request whose unknown outcome requires a relog. `transactions_blocked_by`
names that command and its receipt reason, even after the receipt is evicted. Both fields are
clear while work is pending. An inventory conflict returns HTTP 409 with `busy_inventory`.
Silent moves, ambiguous Parcel shop ends and their same-key retries are documented exceptions below.

Commands can run concurrently unless they share a conflict class. Admission checks merchant,
inventory, same-kind and lifecycle conflicts in that order. A member of multiple classes must
pass each check.

| Class | v2 operations and admission rule |
| --- | --- |
| Merchant | `merchant_open`, `merchant_close`, `buy`, `sell`. One non-terminal receipt. Refusals use `busy_merchant`. |
| Inventory | `buy`, `sell`, `inventory_move`, `loot`. One execution, including loot takes and cleanup after the loot receipt confirms. Refusals use `busy_inventory`, also used for a relog block. |
| Same reply kind | `target` (including its network consider), `say`, and `tell`. One non-terminal receipt per kind. Refusals use `busy_same_kind`. The current v2 API has no separate consider verb. |
| Attack | An active attack lease can renew alongside unrelated commands. The network owner still decides whether an attack starts or renews. |
| Lifecycle | A non-terminal `camp` prevents ordinary admission and cancels unclaimed ordinary work on start, with `lifecycle_pending`. Claimed work can run on. `stop`, `attack_off` and `say "/camp"` remain available. |
| Other | No conflict class. |


The CPU owner expires movement after 1–2000ms and attack after a 1–5000ms lease independently of
caller silence. A new `attack` while attack is on renews the lease: it sends nothing (`OP_AutoAttack 1` goes out only when attack turns on), needs no target, and its receipt is `applied_local` with evidence `{"kind":"lease_extended","extends":<the attack that turned it on>,"lease_ms":N}`. "On" is the network owner's record of its last attack request: an `attack` behind an off or an on still queued is not a renewal. A renewal sets the lease to end `lease_ms` from now, so it can also shorten it. `extends` is null when attack was turned on by a v1 or UI toggle; from then on the lease owns that attack. The lease stays the safety stop: when it ends, `OP_AutoAttack 0` is sent.

**Attack receipts.** The `attack` that turns attack on stays `sent` until its first attributed swing. It then becomes `confirmed`, with evidence `{"kind":"attributed_swing","target_entity":N,"target_command":<the target command that set it, or null>,"combat_id":N,"ack_to_swing_ms":N,"loss_since_on":{"inbound_gaps":N,"resent":N},"packets":[<the on>,<the swing>]}`. `ack_to_swing_ms` is the time from the server's cumulative ACK of the on to the swing's arrival. `loss_since_on` counts what the session saw between the on and the confirmation: new inbound sequence gaps (always 0 here, since a gap disqualifies the swing) and the client's own retransmissions. The transport does not count inbound duplicates, so a server resend that filled no gap is not visible. Only one swing counts. It is the first inbound `OP_Damage` that:
- comes from self;
- lands on the target the network owner bound when it sent the on, in the same zone;
- is a weapon swing: damage type 0, 1, 4 or 36 (blunt, slashing, hand to hand, piercing; eqemu:common/eq_constants.h@cd66dd0a6:824) and no spell. A damage shield (244–249), archery and special attacks such as a kick or bash do not count;
- is a hit or a miss. A blocked, parried or dodged swing is real too but does not count: a spell damage shield's feedback can reach the wire as self to target, type 0, no spell, damage -4, which reads as a dodge (eqemu:zone/attack.cpp@cd66dd0a6:3404);
- arrived at least 400 ms after the server's cumulative ACK of the on. An OutOfOrder ACK does not count: the on is then waiting behind a gap. The server ACKs on receipt but rolls swings before it handles that frame's packets (eqemu:zone/client_process.cpp@cd66dd0a6:406), so a swing arriving soon after the ACK can belong to the previous attack. 400 ms is a margin over that one-frame lag, not a native bound: the attack timer can fire on the first frame after the on (`SetAttackTimer` does not restart a timer that is already enabled, eqemu:zone/attack.cpp@cd66dd0a6:6663), so the real first swing is often passed over and a later one confirms;
- is not near a cast: no `OP_CastSpell` sent from 1 s before the on onwards, none in progress, none ended in the last second. An SPA 193 skill attack sends weapon damage types with no spell ID (eqemu:zone/special_attacks.cpp@cd66dd0a6:2622);
- arrived with no inbound hole open when the on was sent and no new inbound sequence gap since. A packet delivered across a gap may be a retransmission, so its arrival time says nothing about when the server sent it. That attack then waits for its window to end `unknown`;
- is not a riposte counter-hit. Native sends self's counter-hit first and the target's riposte notice (`DMG_RIPOSTED`, damage -3, target to self) right after it (eqemu:zone/attack.cpp@cd66dd0a6:2389-2408). So a qualifying swing is held for 250 ms, and a riposte notice, or an inbound gap that could hide one, in that time discards it.

The evidence window ends, checked after every inbound packet, if the target changes or the bound spawn ID no longer names the spawn it named when the on was sent (it was deleted, died, or the ID was reused). A held swing goes with it. A legacy (v1 or UI) on sent while the attack still waits for its swing also ends the window, since the server may have acted on that on instead. The attack then ends `unknown` / `no_server_evidence_within_window`. Attack itself stays on until its lease or an off ends it: the window ends, not the attack.

If attack ends first by lease expiry or sit, the attack ends `unknown` with `no_server_evidence_within_window`. A zone change ends it `unknown` with `no_server_evidence_within_window`, or with `zone_epoch_changed` when the host's zone fence settles the still-live attack first. A readiness drop or death ends it `unknown` / `not_ready` or `dead`: every halt runs after the host has fenced the still-live attack in the same frame. An explicit `attack_off` before any swing ends it `unknown` / `superseded_by_safety_command`. A renewal is never confirmed, and `target` stays `sent` → `unknown` (`OP_TargetMouse` gets no reply): the confirming swing is the evidence that the target took.

**Camp with attack on** sends `OP_Camp`, the sitting `OP_SpawnAppearance`, then one `OP_AutoAttack 0`. For an ordinary player, native's camp handler only starts the 29 s camp timer (eqemu:zone/client_packet.cpp@cd66dd0a6:4294), and neither it nor the sit clears `auto_attack`; only `OP_AutoAttack`, `OP_AutoFire` and a new `Client` do. For that player the order changes nothing on the server: attack stops a few milliseconds after the camp starts instead of before. Two cases differ, and neither applies to a test character today. A GM is disconnected at once, unless the GM fast-camp rule is on (4280–4290), so the off arrives after the session ended. An RoF2 player engaged with a parcel merchant is stood up and the camp refused (4272–4276); the off still goes out. There is no capture of the stock client's order for comparison, so the order is kept until one shows off before camp. Movement uses the shared 35 units/sec
intent and real collision; a local result does not prove the server accepted the resulting position.
Stop, attack-off, death, connection loss, shutdown and a new zone entry stop applicable control.
`stop` stops movement; use `attack_off` separately to stop attacking.

Attack-off on the wire.

- **Implicit stops.** These are lease expiry, readiness loss, death, zone entry, `sit` and `camp`. They send `OP_AutoAttack 0` only while the last attack packet the client sent was on; with attack already off, they send nothing, as a real client does. A zone entry resets that state to off, because the new zone's server starts with attack off.
- **Explicit `attack_off`.** Once claimed, it sends its own `OP_AutoAttack 0`, attributed to it in `/v2/player/packets?command=<id>`, even when the client believes attack is off. Two explicit offs accepted before one send are two packets. Its receipt stays `accepted` until the network owner settles it, normally within one network tick:
  - `applied_local` with evidence `{"kind":"attack_off_sent","packets":[n],"server_confirmed":false}` once its packet is queued into the reliable window, which retransmits it until acknowledged (the trace row's `acked_at_ms` shows acknowledgement);
  - `refused` with reason `stale_zone_epoch_before_dispatch` and evidence `{"kind":"attack_off_not_sent","packets":[]}` when the zone it was accepted in ended first. Such an off is not sent into the next zone.

  Death, link loss and geometry loading leave `attack_off` available: it is the safety stop for that moment. When the session ends (including a kick or a logout deadline), a queued off that no network owner will send ends `refused` with reason `not_ready`, or `stale_zone_epoch_before_dispatch` if its zone had already ended. The first shutdown frame closes admission and settles an off whose claim is still unclaimed. If shutdown reaches an off after the claim and before its send record, its receipt is `unknown`. That claimed execution may still send its one packet. Every refused `attack_off` carries the `attack_off_not_sent` evidence, whichever step refused it. A burst of explicit offs goes out at most 8 per network tick, in order.
- **An implicit stop queued with an explicit off** adds no packet if the explicit off sends.
  If the explicit claim fails, the independent stop can still send an untagged off. A refused
  explicit off by itself sends nothing and leaves the running lease in force.
- **v1 and UI requests.** v1 `DELETE /v1/combat/attack` and UI toggles also always send, even over a queued off or a queued on (which they replace), but they carry no packet attribution and no zone.

| Operation kind | Fields / limits |
| --- | --- |
| `move_for` | `east`, `north` in [-1,1], `duration_ms` 1–2000; normalized direction, stand first |
| `stop` | none; priority movement stop |
| `target` | `entity_id` from the current received roster |
| `attack` | `lease_ms` 1–5000; turning attack on needs a live received NPC target within 30 units; a renewal while on needs none |
| `attack_off` | none; priority attack stop; always sends its own `OP_AutoAttack 0` while its zone lasts |
| `loot` | `entity_id` of a received dead NPC within 20 units; ordinary loot protocol |
| `sit`, `stand` | none; sit stops movement and attack (attack-off only if attack is on) |
| `say` | `text`, maximum 512 bytes. `/camp` toggles camp locally |
| `tell` | `recipient`, `text` |
| `merchant_open` | `entity_id`, received within 30 units |
| `merchant_close` | none |
| `buy` | catalog `slot`, `quantity:1`; request also needs current `inventory_revision`, `merchant_revision` |
| `sell` | inventory `slot`, positive `quantity`; both revision fields required |
| `inventory_move` | `from_slot`, `to_slot` 0–32, `quantity:1`; inventory revision required |
| `camp` | none; ordinary camp and process shutdown |
| `goto` | `x`, `y` finite; optional finite `z`; `tolerance` 1.0–50 (default 2); `z_tolerance` 1–50 (default 8, used only with `z`); `timeout_ms` 1–120000, required. Out of range or an unknown field: `invalid_operation`. Stand first. See [Completions](#completions) |
| `face` | exactly one of `heading` (degrees in [0, 360), 0 = north, counter-clockwise, the convention of `self.heading`) or `entity_id` (from the received roster, faced once at the claim, not tracked). Otherwise, out of range or an unknown field: `invalid_operation` |
| `jump` | none; one controller jump. Needs standing, on the ground, out of water; allowed while moving |

Receipts distinguish `accepted`, `sent`, `applied_local`, `confirmed`, `refused`, `unknown`.
Each receipt carries `terminal`, `accepted_at_ms` and `updated_at_ms` on the host clock. `reason` is
always a snake_case code. A validation failure is `invalid_operation`, with prose in `detail`.
Inventory moves with a quantity other than one or a slot outside 0–32 fail validation at admission.
Only `accepted` and `sent` are non-terminal. Each admitted ID can execute once in this session.
Admission starts a 2-second claim deadline. If a single-slot mailbox is occupied, the host retries
each tick. If the mailbox stays occupied through the deadline, the receipt is `refused` with
`network_mailbox_busy`. A queued command that misses its network claim deadline is `refused` with
`dispatch_timeout`. A claim for a different zone is `refused` with
`stale_zone_epoch_before_dispatch`.

Fences settle live receipts according to who won the claim. A successful cancellation gives
`refused`. A fence after claim gives `unknown`. Death fences ordinary work and leaves readiness,
`stop`, `attack_off` and camp available. A priority stop cancels an unclaimed move, and
`attack_off` cancels unclaimed attacks. The network owner takes queued priority offs before
ordinary work.

A completed camp uses the EXIT line. When `say "/camp"` cancels a running camp, the first camp
ends `unknown` with reason `cancelled`. If the start is still queued when the toggle arrives,
the start ends `refused` with reason `cancelled`, and the toggle sends nothing. In both cases the
toggle ends `applied_local` with `evidence.kind: "camp_cancelled"`, `evidence.cancels` naming the camp, and any standing packet
in `evidence.packets`. The camp owns its `OP_Logout` row in the packet trace. If a legacy
camp is already running, a new v2 camp settles `unknown` with `tracking_lost` and a detail
explaining that the existing camp owns the timer.

| Check | Reason |
| --- | --- |
| `target`, `merchant_open`, `loot`: entity missing or too far away | `entity_not_received`, `entity_out_of_range` |
| `target`, `merchant_open`: received entity is dead | `entity_dead` |
| `loot`: received entity is alive or is a player corpse | `entity_not_lootable` |
| Starting `attack` with no live NPC target in range | `no_live_npc_target_in_range` |
| `buy`, `sell`: no open merchant | `merchant_closed` |
| `buy`: requested merchant slot was never received | `catalog_slot_not_received` |
| `sell`, `inventory_move`: item missing from the requested slot | `item_not_in_slot` |
| `sell`: requested quantity exceeds the stack | `quantity_exceeds_stack` |
| `goto`, `jump`: sitting, or no controller body | `stand_before_moving` |
| `jump`: in water (checked first), or not on the ground | `in_water`, `not_grounded` |
| `face`: a `goto` or `move_for` is running | `moving` |
| `face`: `entity_id` missing from the roster | `entity_not_received` |

These are dispatch checks: the receipt is admitted (202) and then refused, with no completion owed.

The network drain can also refuse `target` with `entity_not_received` if the target despawns
after dispatch, or `inventory_move` with `item_not_in_slot` if the source slot becomes empty.

A network command reports `sent` when the transport accepts its first owned packet. For a
reliable packet, acceptance means entry into the retransmit window. `evidence.packets` contains
trace row numbers through the terminal transition. The packet trace filtered by command remains
available for later execution packets, such as loot item takes and the close after a corpse-open
confirmation. Readiness loss, death or zone departure stops loot item takes and allows the
cleanup close. A tagged loot request still waiting to open is dropped on death. Confirmed loot evidence names `action: "loot"` and comes from the reply to the
execution that opened the corpse. Buy, sell and merchant-open confirmation use the correlated
server echo. An empty `OP_ShopEndConfirm` refuses a pending buy with `server_refused` only when
the merchant's RoF2 open reply has a known tab mask without Parcel, parcel engagement is
clear, and no UI or v1 buy or client `OP_ShopEnd` remains unanswered. An unanswered
`OP_ShopRequest` does not prevent refusal. Native's handler sends only `OP_ShopRequest`
replies or returns silently. It never calls `SendMerchantEnd`, and replies travel in order
(`eqemu:zone/client_packet.cpp@cd66dd0a6:14589-14708`,
`eqemu:zone/client.cpp@cd66dd0a6:13276-13286`). Other shop-end shapes leave the buy
`unknown` / `attribution_ambiguous`.

A fence that wins after buy claim and before the first send suppresses the entire buy.
At `3b6fbbd` a claimed buy in that window sent `OP_ShopRequest` and suppressed
`OP_ShopPlayerBuy`. Now it sends neither packet, as with `dispatch_timeout`.
The native buy handler's three shop-end paths return before debiting coin
(`eqemu:zone/client_packet.cpp@cd66dd0a6:14144-14153`,
`eqemu:zone/client_packet.cpp@cd66dd0a6:14188-14196`,
`eqemu:zone/client_packet.cpp@cd66dd0a6:14250-14261`). The same packet answers a client
`OP_ShopEnd` and a trader end, and can be sent by parcel pruning
(`eqemu:zone/client_packet.cpp@cd66dd0a6:14121-14123`,
`eqemu:zone/client_packet.cpp@cd66dd0a6:15804-15818`,
`eqemu:zone/worldserver.cpp@cd66dd0a6:3680-3694`).

A tagged merchant open that shares an unanswered request's merchant ID ends
`unknown` / `attribution_ambiguous`. The reply carries no request ID. In particular,
native can answer the v2 `merchant_close` packet, an `OP_ShopRequest` with command 0,
with Open. That reply alone cannot confirm a subsequent open for the same NPC.
`eqemu:zone/client_packet.cpp@cd66dd0a6:14623-14635`.

A sell confirms when `OP_ShopPlayerSell` echoes the merchant and top-level inventory slot.
The receipt includes the echo in `evidence.packets`. The native handler credits coin and removes
inventory before sending its success echo
(`eqemu:zone/client_packet.cpp@cd66dd0a6:14464`,
`eqemu:zone/client_packet.cpp@cd66dd0a6:14556-14579`).
A presell script veto echoes the merchant with slot `-1`, zero quantity and zero price. An
attributable veto settles `refused` with `sell_vetoed`. Invalid inputs, out-of-range merchants,
missing items, no-drop items and invalid stack quantities return without a sell echo. A missing
item record or instance can also emit red chat
(`eqemu:zone/client_packet.cpp@cd66dd0a6:14374-14429`).
A slotless echo with a nonzero quantity or price is not native's veto and settles nothing.
A veto names only the merchant: it answers one unanswered UI sell of that merchant, but not
which one when there are several, so those stay unanswered until the vetoes counted for the
merchant cover all of them. No shop packet (sell echo or shop end) that arrives after the six-second
evidence window is the sell's evidence, even if the window's sweep has not run yet. The expired sell's key is then
kept as an unanswered sale, so its late echo makes the next sell of that key
`attribution_ambiguous` instead of confirming it.

`target` still sends `OP_TargetMouse` and ends `unknown` with `no_server_receipt_in_protocol`
after its send. An attack that turns attack on waits for its first attributed swing (see
Attack receipts).
An inventory move is applied locally. It waits up to 500 ms for an attributable resync of the
moved slots. The resync is an `OP_ItemPacket` with `ItemPacketTrade` and placeholder item 22292,
followed by another item packet for the actual slot contents or `OP_DeleteItem` for an empty slot.
The server inventory wins. An attributable resync ends the move `refused` / `server_refused` and
its packets appear in `evidence.packets`. Silence ends the move `unknown` /
`no_server_receipt_in_protocol`, without a relog block or stale revision.
A later move overlapping unanswered slots in the same zone still applies locally, and resync
packets still update the inventory. Those packets cannot settle the later receipt because a
prior move could have caused them. Bag-content moves share the resync slot of their
parent bag, including the cursor. This applies to v2 moves and moves from the UI or v1.
`eqemu:common/inventory_profile.cpp@cd66dd0a6:1061-1083`,
`eqemu:zone/inventory.cpp@cd66dd0a6:2238-2331`.

#### Which unknown outcomes require relog

A reliable send counts when it enters the transport's resend window. At a fence, the outcome
depends on whether the inventory-changing request reached that window. A claim alone does not
count. A failed socket attempt that remains queued can still reach the server. Readiness drops
at 500 ms without a network tick or 15 s without a datagram
(`crates/eqoxide-headless/src/runtime.rs`, `host_ready` and the link ages in `run_host`).
The `not_ready` reason covers the readiness fence, including shutdown before disconnect.
A pre-claim `refused` / `not_ready` never sets the flag.

| Operation | Unknown reason | Inventory-changing request sent? | Blocks? | Can block without timeout, death, zone change or disconnect? |
| --- | --- | --- | --- | --- |
| `buy` | `attribution_ambiguous` on an empty shop end with retained Parcel engagement and no competing buy or own shop end | Yes | **No**, deliberate exception | — |
| `buy` retry | `attribution_ambiguous` on an echo shared only with an unanswered Parcel-exception buy, with no unanswered UI or v1 buy (current engagement does not matter) | Yes | **No**, deliberate exception | — |
| `buy` | Other `attribution_ambiguous` | Yes | Yes | Yes, competing UI or v1 shop traffic |
| `buy` | `tracking_lost` | Check the send if the response channel closes or the fence wins | If sent | No, loss of the response path |
| `buy` | `no_server_evidence_within_window` | Yes on network expiry. Check the send on host deadline. | If sent | No |
| `buy` | `dead` | Depends on fence timing | If sent | No |
| `buy` | `zone_epoch_changed` | Depends on fence timing | If sent | No |
| `buy` | `not_ready` | Depends on fence timing | If sent | No for a stall, shutdown or disconnect. |
| `sell` | `attribution_ambiguous` | Yes | Yes | Yes, competing UI or v1 sell |
| `sell` | `tracking_lost` | Yes, a shop end of any payload | Yes | Yes, see parcel-prune exception below |
| `sell` | `no_server_evidence_within_window` | Yes | Yes | No |
| `sell` | `dead` | Depends on fence timing | If sent | No |
| `sell` | `zone_epoch_changed` | Depends on fence timing. A network epoch reap follows a send. | If sent | No |
| `sell` | `not_ready` | Depends on fence timing | If sent | No for a stall, shutdown or disconnect. |
| `inventory_move` | `no_server_receipt_in_protocol` | Yes on the normal drain. A winning pre-send fence suppresses the move. | No | — |
| `inventory_move` | `dead` | Depends on fence timing | No | — |
| `inventory_move` | `zone_epoch_changed` | Depends on fence timing | No | — |
| `inventory_move` | `not_ready` | Depends on fence timing | No | — |
| `give` | — | No v2 operation | No | — |
| `loot` | `attribution_ambiguous` | Yes, `OP_LootRequest`. Only cleanup follows. | Yes | No, requires an earlier unanswered open and defensive close |
| `loot` | `no_server_evidence_within_window` | Yes on open timeout. A queued timeout can precede the open. | If sent | No |
| `loot` | `dead` | Depends on whether the open was sent | If sent | No |
| `loot` | `zone_epoch_changed` | Depends on whether the open was sent | If sent | No |
| `loot` | `not_ready` | Depends on whether the open was sent | If sent | No for a stall, shutdown or disconnect. |

A loot open can transfer or split coin before the server replies. The native handler credits the coin,
removes cash from the corpse, then saves
(`eqemu:zone/corpse.cpp@cd66dd0a6:1285-1303`). An ambiguous open therefore requires relog
even though the client sends only its cleanup close and sends no item takes.
A blocking outcome retains its block for the session. Late echoes cannot clear it. Use normal
camp/save/relog to reconcile.

### Completions

`goto`, `face` and `move_for` (design A2.6) are `applied_local` as soon as the controller takes
them, but what they did is known later. Their receipt then also owes a **completion**:

- `completion_pending: true` appears on the receipt with its terminal status. When the completion
  is written it becomes `false`. Only these three operations carry the field. A script can use it to tell "terminal and running" (`true`) from "terminal and done" (`false`).
- `completion` is absent until written, then `{"result","at_ms",...}`. It is written exactly once
  and never changes; `status`, `reason` and `evidence` never change either.
- A `command_completed` event carries `command_id` and the same `completion` object. Its wrapper
  carries the event `cursor` and `at_ms`, as every event's does.
- A receipt that owes a completion is never evicted, and counts toward the 64-receipt live limit
  until its completion is written: with 64 receipts live or owing, the 65th ordinary command gets
  503 `live_command_limit` ([HTTP control](#http-control)).
- A refused operation owes none. `jump` owes none.
- An interruption's completion (a zone or readiness fence, a lifecycle start, supersession, a stop)
  is written by the host in the tick of its cause, **except a completion that must name a packet.**
  A goto's completion names its rest update, and a face's names its heading update. It is written
  once that packet is in the trace, so it may trail its cause by a bounded wait. The motion
  itself always ended in the tick of the cause. When the packet never came, `rest_update` is null
  and `rest_update_missing` says why (below).
- When the session ends, by any path including host teardown, every receipt still owing completes:
  a move, goto or face `interrupted` / `not_ready`, a goto waiting for its rest with
  `rest_update_missing: "not_ready"`. The control journal completes any receipt the host lost track
  of the same way.

`move_for` completions: `expired`; `stopped` with `by` (the stop's ID); `superseded` with `by` (the
later `move_for` or `goto`); `interrupted` with `reason` `sit`, `dead`, `zone_entry`, `not_ready` or
`camp`. Only an explicit `camp` interrupts a `move_for` (once its packets are sent), as before
this work. A `say "/camp"`, and a sit the server applies, leave a running `move_for` and the attack
lease as they were. The `motion_expired` and `motion_stopped` events are unchanged and are
published for `move_for` only.

**Clocks.** `move_for` runs on the host's wall clock and `goto` on physics time. `move_for` is a
dead-man lease of at most 2 s: it must end that long after its claim even if the host stalls, so
the body never runs on after a caller goes silent. Its shipped timing is also part of the routine
census. A goto lasts up to 120 s, and its rules measure movement, which happens only on physics
steps. A host stall therefore neither shortens a goto nor ends it `blocked` (design A7).

The body moves by physics time, and each step counts at most 50 ms. A stall during a `move_for`
therefore shortens the distance it covers: its lease still ends on time, but the stalled time moved
nothing. This is deliberate, and `move_for` will not move to physics time (central-6ly1.11 F11).
A script that needs a distance should use `goto`. Zone geometry loading was the main source of
such stalls, and it now runs off the host loop (see [Geometry loading](#geometry-loading)).

#### `goto`

A goto walks a straight line toward the goal using the controller's existing movement and
collision. The wish points at the goal in 2-D and the heading follows it. On the step that would
overshoot, the host lowers that step's speed so the body stops on the goal. Its time is physics
time: each physics step counts at most 50 ms (design A7), and a tick with no geometry does not
count. Each step evaluates, in this order:

1. `arrived`: the 2-D distance is at most `tolerance`, and `|dz|` at most `z_tolerance` when `z`
   was given.
2. `arrived_z_mismatch`: the 2-D distance is at most `tolerance` but `|dz|` exceeds `z_tolerance`
   (only with `z`). It ends at once.
3. `blocked`: over the last 1000 ms of physics time the 2-D distance to the goal fell by less than
   0.5. First evaluated at 1000 ms. The window and threshold are constants.
4. `timeout`: physics time reached `timeout_ms`.

It also ends `stopped` (a `stop`, with `by`), `superseded` (a later `goto` or `move_for`, with `by`),
or `interrupted` with `reason` `sit`, `dead`, `zone_entry`, `not_ready` or `camp`. A goto ends
`interrupted` on the step the player is seated by any path. That covers a local `sit`, a sit the
server applies through its `OP_SpawnAppearance`, and a camp start (explicit or `say "/camp"`,
which the network owner seats). The reason is `camp` while a camp is live, otherwise `sit`. A goal
already within tolerance at the claim completes `arrived` (or `arrived_z_mismatch`) at once, with
`elapsed_ms: 0`.

Obstacles:

- it keeps the straight line and the controller's existing collision;
- it slides along walls;
- it steps up to STEP_UP;
- it auto-hops low barriers on its cooldown;
- it does not avoid ledges: it walks off and falls. A drop deeper than the controller's ground probe (about 199 units) holds the body at the edge instead, and the goto ends `blocked` (see Known windows);
- in water it moves with the controller's surface swim;
- a server correction mid-goto does not end it;
- a dead end shows as `blocked` within about 1 s of no progress;
- there is no pathfinding.

A server correction is counted in `corrections`, and steering resumes from the corrected position.
The `blocked` window restarts there, so the progress the correction erased does not end the goto.
Under continuous corrections (each within 1 s of the last) a goto therefore never reports
`blocked`. It ends `timeout`, with a high `corrections` count.

Every goto completion carries `result`, `at_ms`, `final_position` (the local body position),
`distance_2d`, `dz` (body z minus goal z, or null without `z`), `elapsed_ms` (physics time),
`corrections`, `fell` (true when, during the goto, the body dropped more than STEP_UP below where
its airborne stretch began, by the controller's airborne tracking), `server_position` (the state's
`self.server_position` at that moment, or null) and `rest_update`. `stopped` and `superseded` add
`by`, `interrupted` adds `reason`, and `blocked` adds `progress` (the 2-D distance gained over the
window, which can be negative).

**`rest_update`** is `{n, seq}` of the owned rest `OP_CLIENT_UPDATE` sent after the goto ended: `n`
is its row in the [packet trace](#packet-trace) and `seq` that row's `fields.sequence`. It is
matched by owner and trace order: the first rest owned by the goto with an `n` above every update
the goto owned when it ended, never by position. Which ends send a rest:

| End | Rest update | Completion written |
| --- | --- | --- |
| `arrived`, `arrived_z_mismatch`, `blocked`, `timeout`, `stopped`, `interrupted` / `sit` or `camp` | Sent through the stop flush, owned by the goto even when the unsent window also holds a motion it superseded. When the flush owes none (the body was already at rest and said so, as against a wall), the end asks for one more rest, owned by the goto, at the same position; its trace row's reason is `rest_requested` (the wire bytes are a rest's) | When the rest is in the trace |
| `interrupted` / `dead` while the zone and link are still ready | The same: the body keeps stepping, with no wish, until the rest is sent | When the rest is in the trace |
| `interrupted` / `zone_entry` or `not_ready`, and death after readiness is lost | None: the session is fenced | At once, `rest_update: null` |
| `superseded` | None owed to it: the new motion keeps the body moving. When the new command is a goto already within tolerance, the body does stop, and the stop flush's rest is owned by the superseded command (not by the new goto, which completed at once); neither completion names it | At once, `rest_update: null` |
| Already within tolerance at the claim (`arrived` at once) | None. This is the accepted no-motion exception: nothing moved, so no stop is owed | At once, `rest_update: null` |

The wait is 1 s from the end, or from the landing when the body is airborne (below), at most 10 s
in the air. Without a rest, `rest_update` is null and `rest_update_missing` says why:

- `no_rest_within_1000_ms`: the wait lapsed;
- `airborne_beyond_10000_ms`: the body was still airborne 10 s after the end;
- `superseded`, with `superseded_by`: a `goto` or `move_for` started before the rest went out. A
  stop and a new movement command in the same tick are the usual case. The new motion keeps the
  body moving, so the stop never reaches the wire and the first goto says so;
- `zone_entry`, `not_ready` or `dead`: that loss cut the wait short.

A goto 10 units east with the default tolerance, from the census session
(`runtime_census_tests`). It stops on entering the tolerance, 1.6 units short:

```json
{"at_ms":921,"corrections":0,"distance_2d":1.600001335144043,"dz":null,"elapsed_ms":240,"fell":false,
 "final_position":[8.399998664855957,0.0,0.0],"rest_update":{"n":2,"seq":1},"result":"arrived",
 "server_position":null}
```

#### No rest update in mid-air

A rest update says "standing here" with zero delta and animation 0, so none is sent while the body
is airborne. **The gate is the controller's airborne tracking**
(`CharacterController::airborne_start_z().is_some()`, published as the controller view's
`airborne`). It is set from the step where a jump, an auto-hop or a fall leaves the ground until
the landing. It is not "off the ground": swimming, climbing and levitating end the airborne
stretch, so a swimmer at rest still sends its rest. A teleport or server correction also ends it,
so a body dropped by one is not airborne. While airborne:

- position updates go on as `moving` at the usual 280 ms throttle, so the server sees the arc;
- the rest a motion owes, and a face's heading update, wait. The first resting step after the
  landing sends the rest;
- a goto that ends, or is stopped, in the air waits for that landing rest and names it. The 1 s
  wait restarts on every airborne step, so it runs from the landing. An ordinary jump (31 u/s up,
  gravity 120 u/s²) is in the air 0.52 s and rises 4 units. A fall from 190 units takes about
  2 s, and its goto completes about 1 s after landing. A body still in the air 10 s after the end
  (about 1 200 units at the 128 u/s terminal speed) completes with `airborne_beyond_10000_ms`.

On the ground nothing changes: a grounded rest goes out exactly when it did before.

#### `face` and `jump`

`face` turns the controller at once (`applied_local`, evidence `{"kind":"controller_heading",
"heading"}`) and queues one heading-only position update: the current position, zero delta,
animation 0, the new heading, reason `heading`, owned by the face. It bypasses the 280 ms rest
spacing. It waits behind a motion's own stop flush, an airborne body, and an unadopted server
correction. Completions:

- `heading_sent` with `heading` and `update: {n, seq}` of the owned update. It proves the update
  was sent, not that the server applied it;
- `superseded` with `by`: a newer face, or a `goto` or `move_for` that starts while the update is
  still queued. Once the network owner has taken an update it is sent, and that face completes
  `heading_sent`, even if a newer face follows;
- `interrupted` with `reason`:
  - `correction_pending`: queued 2 s in total behind an unadopted correction;
  - `held_beyond_10000_ms`: queued 10 s for any other reason (a stop flush owed, a long fall);
  - `zone_entry`: the zone entry cleared it before it was sent;
  - `not_ready`, `dead`: the session lost readiness, or the player died, before it was sent;
  - `update_not_recorded`: the network owner took it, but its packet was not in the trace within
    1 s. It is recorded in the same network tick, so this is a failure bound, not a wait.

`jump` sets the controller's jump for the next physics step (`applied_local`, evidence
`{"kind":"controller_jump"}`) and owes no completion. Its position updates belong to no command.
On the wire it sends moving updates through its arc and one rest on landing. No rest is sent at
the apex.

### Terminal outcomes by operation

A dash in the reason or evidence column means the field is absent. **Owned rows** are
packet-trace row numbers attributed to this ID when the receipt settled. They appear as
`evidence.packets`. Rows marked `transport_accepted` omit `evidence` if no packet was owned.
An outbound row proves transport acceptance. Read [Packet trace](#packet-trace) for
ACKs and later packets. **If sent** means the inventory-changing request entered the resend
window. See [Which unknown outcomes require relog](#which-unknown-outcomes-require-relog) and
[Known windows](#known-windows) for the exceptions.

| Operation | Terminal status / reason | Evidence or trigger | `evidence.kind` / `evidence.packets` | Sets relog block? | Source |
| --- | --- | --- | --- | --- | --- |
| `move_for` | `applied_local` / — | Controller intent installed | `controller_intent` / absent | No | [Dispatch][outcome-dispatch] |
| `move_for` | `refused` / `stand_before_moving` | Sitting or no controller body | — | No | [Dispatch][outcome-dispatch] |
| `move_for` (completion) | `expired` | `duration_ms` elapsed | — | No | [Host step][outcome-step] |
| `move_for` (completion) | `stopped`, with `by` | A `stop` claimed | — | No | [Dispatch][outcome-dispatch] |
| `move_for` (completion) | `superseded`, with `by` | A later `move_for` or `goto` claimed | — | No | [Supersession][outcome-supersede] |
| `move_for` (completion) | `interrupted`, with `reason` `sit`, `dead`, `zone_entry`, `not_ready` or `camp` | Sit or camp claim sent, death, zone entry, readiness loss | — | No | [Halt][outcome-halt], [host step][outcome-step] |
| `goto` | `applied_local` / — | Goal installed | `controller_goal` (`goal`, `tolerance`, `z_tolerance`, `timeout_ms`, `server_position_confirmed: false`) / absent | No | [Dispatch][outcome-dispatch] |
| `goto` | `refused` / `stand_before_moving` | Sitting or no controller body | — | No | [Dispatch][outcome-dispatch] |
| `goto` | `refused` / `invalid_operation` | Field out of range, or unknown field | — | No | [Admission][outcome-validate] |
| `goto` (completion) | `arrived` | 2-D distance ≤ `tolerance` and, with `z`, `\|dz\|` ≤ `z_tolerance`; also at the claim | — | No | [Goto rules][outcome-goto] |
| `goto` (completion) | `arrived_z_mismatch` | 2-D distance ≤ `tolerance`, `\|dz\|` > `z_tolerance` | — | No | [Goto rules][outcome-goto] |
| `goto` (completion) | `blocked`, with `progress` | Less than 0.5 of 2-D progress over 1000 ms of physics time | — | No | [Goto rules][outcome-goto] |
| `goto` (completion) | `timeout` | Physics time reached `timeout_ms` | — | No | [Goto rules][outcome-goto] |
| `goto` (completion) | `stopped`, with `by` | A `stop` claimed; waits for the rest update | — | No | [Dispatch][outcome-dispatch] |
| `goto` (completion) | `superseded`, with `by` | A later `goto` or `move_for` claimed; `rest_update: null` | — | No | [Supersession][outcome-supersede] |
| `goto` (completion) | `interrupted`, with `reason` `sit`, `camp` | Sit, camp or `say "/camp"` claim sent; waits for the rest update | — | No | [Host step][outcome-step] |
| `goto` (completion) | `interrupted`, with `reason` `dead` | Death while the session is still ready; waits for the rest update | — | No | [Host step][outcome-step] |
| `goto` (completion) | `interrupted`, with `reason` `zone_entry`, `not_ready` (also a death once readiness is lost) | Zone entry, readiness loss, session end; `rest_update: null` at once | — | No | [Halt][outcome-halt] |
| `goto` (completion) | `arrived` at once, `rest_update: null` | Already within tolerance at the claim: the accepted no-motion exception, no rest owed | — | No | [Dispatch][outcome-dispatch] |
| `face` | `applied_local` / — | Heading applied, heading update queued | `controller_heading` / absent | No | [Dispatch][outcome-dispatch] |
| `face` | `refused` / `moving` | A `goto` or `move_for` is running | — | No | [Dispatch][outcome-dispatch] |
| `face` | `refused` / `entity_not_received` | `entity_id` not in the roster | — | No | [Dispatch][outcome-dispatch] |
| `face` | `refused` / `invalid_operation` | Not exactly one of `heading`, `entity_id`; out of range; unknown field | — | No | [Admission][outcome-validate] |
| `face` (completion) | `heading_sent`, with `heading`, `update` | The owned heading update is in the packet trace | — | No | [Face][outcome-face], [heading send][outcome-heading-send] |
| `face` (completion) | `superseded`, with `by` | A newer face, or movement starting while the update waits | — | No | [Face][outcome-face] |
| `face` (completion) | `interrupted`, with `reason` `correction_pending` | Queued 2 s in total behind an unadopted correction | — | No | [Face][outcome-face] |
| `face` (completion) | `interrupted`, with `reason` `held_beyond_10000_ms` | Queued 10 s behind a stop flush or an airborne body | — | No | [Face][outcome-face] |
| `face` (completion) | `interrupted`, with `reason` `zone_entry` | Zone entry cleared it unsent | — | No | [Face][outcome-face] |
| `face` (completion) | `interrupted`, with `reason` `update_not_recorded` | Taken by the network owner, no packet in the trace within 1 s | — | No | [Face][outcome-face] |
| `face` (completion) | `interrupted`, with `reason` `not_ready` or `dead` | Readiness loss, session end or death while unsent | — | No | [Halt][outcome-halt] |
| `jump` | `applied_local` / — | Jump set for the next physics step | `controller_jump` / absent | No | [Dispatch][outcome-dispatch] |
| `jump` | `refused` / `stand_before_moving` | Sitting or no controller body | — | No | [Dispatch][outcome-dispatch] |
| `jump` | `refused` / `in_water` | Body in water | — | No | [Dispatch][outcome-dispatch] |
| `jump` | `refused` / `not_grounded` | Body not on the ground | — | No | [Dispatch][outcome-dispatch] |
| `stop` | `applied_local` / — | Movement intent cleared | `controller_stopped` / absent | No | [Dispatch][outcome-dispatch] |
| `target` | `refused` / `entity_not_received` | Missing spawn at dispatch or drain | — | No | [Entity check][outcome-entity], [target drain][outcome-target] |
| `target` | `refused` / `entity_dead` | Dead spawn at dispatch | — | No | [Entity check][outcome-entity] |
| `target` | `refused` / `entity_out_of_range` | Beyond 500 units | — | No | [Dispatch][outcome-dispatch] |
| `target` | `unknown` / `no_server_receipt_in_protocol` | No target receipt. Consider and later swings do not settle it. | `transport_accepted` / outbound `OP_TargetMouse`, `OP_Consider` | No | `eqemu:zone/client_packet.cpp@cd66dd0a6:15125` |
| `attack` | `applied_local` / — | Lease renewed | `lease_extended` / absent | No | [Dispatch][outcome-dispatch] |
| `attack` | `confirmed` / — | First attributable `OP_Damage` swing after on ACK and evidence hold | `attributed_swing` / outbound `OP_AutoAttack 1` + inbound swing | No | `eqemu:zone/attack.cpp@cd66dd0a6:4531` |
| `attack` | `refused` / `no_live_npc_target_in_range` | Start needs a live NPC target within 30 units | — | No | [Dispatch][outcome-dispatch] |
| `attack` | `unknown` / `no_server_evidence_within_window` | Attack or bound-target evidence window ends without an attributable swing | `transport_accepted` / owned rows, normally outbound on | No | [Attack tracker][outcome-attack] |
| `attack_off` | `applied_local` / — | Reliable off accepted for send | `attack_off_sent` / outbound `OP_AutoAttack 0` | No | [Off settlement][outcome-off] |
| `attack_off` | `refused` / `stale_zone_epoch_before_dispatch` | Old zone ended before off sent | `attack_off_not_sent` / `[]` | No | [Off settlement][outcome-off] |
| `attack_off` | `refused` / `not_ready` | Session ended before queued off sent | `attack_off_not_sent` / `[]` | No | [Off settlement][outcome-off] |
| `sit` | `unknown` / `no_server_receipt_in_protocol` | No correlated pose receipt | `transport_accepted` / outbound `OP_SpawnAppearance`, plus owned `OP_AutoAttack 0` if sent | No | `eqemu:zone/client_packet.cpp@cd66dd0a6:14771` |
| `stand` | `unknown` / `no_server_receipt_in_protocol` | No correlated pose receipt | `transport_accepted` / outbound `OP_SpawnAppearance` | No | `eqemu:zone/client_packet.cpp@cd66dd0a6:14771` |
| `say` (ordinary) | `unknown` / `no_server_receipt_in_protocol` | No correlated chat receipt | `transport_accepted` / outbound `OP_ChannelMessage` | No | `eqemu:zone/client_packet.cpp@cd66dd0a6:4559` |
| `tell` | `unknown` / `no_server_receipt_in_protocol` | No correlated chat receipt | `transport_accepted` / outbound `OP_ChannelMessage` | No | `eqemu:zone/client_packet.cpp@cd66dd0a6:4559` |
| `say "/camp"` | `applied_local` / — | Cancels a queued or running camp | `camp_cancelled` / `[]` if queued, outbound standing `OP_SpawnAppearance` if running | No | [Camp toggle][outcome-camp-toggle], [camp drain][outcome-camp] |
| `camp` | `unknown` / `cancelled` | Running camp cancelled by toggle | `transport_accepted` / original camp's owned rows | No | [Camp tracker][outcome-camp-tracker] |
| `say "/camp"` (start) | `unknown` / `cancelled` | Running camp cancelled by toggle | `transport_accepted` / original camp's owned rows | No | [Camp tracker][outcome-camp-tracker] |
| `camp` | `refused` / `cancelled` | Toggle cancels queued start | — | No | [Camp toggle][outcome-camp-toggle] |
| `camp` | `unknown` / `tracking_lost` | Camp timer already running | — | No | [Camp drain][outcome-camp] |
| `camp` | `unknown` / `not_ready` | Session ends after claim. Use the EXIT line for camp completion. | `transport_accepted` / owned `OP_Camp`, sit, off if attributed, and `OP_Logout` if sent | No | [Session teardown][outcome-end], `eqemu:zone/client_packet.cpp@cd66dd0a6:10265-10275` |
| `say "/camp"` (start) | `unknown` / `not_ready` | Session ends after claim. Use the EXIT line for camp completion. | `transport_accepted` / owned `OP_Camp`, sit, and `OP_Logout` if sent | No | [Session teardown][outcome-end], `eqemu:zone/client_packet.cpp@cd66dd0a6:10265-10275` |
| `loot` | `refused` / `entity_not_received` | Corpse missing | — | No | [Dispatch][outcome-dispatch] |
| `loot` | `refused` / `entity_not_lootable` | Alive or player corpse | — | No | [Dispatch][outcome-dispatch] |
| `loot` | `refused` / `entity_out_of_range` | Beyond 20 units | — | No | [Dispatch][outcome-dispatch] |
| `loot` | `confirmed` / — | Attributable successful `OP_MoneyOnCorpse` | `server_action_receipt` (`action: loot`, `detail: corpse_opened`) / open + reply | No | `eqemu:zone/corpse.cpp@cd66dd0a6:1276-1305` |
| `loot` | `refused` / `server_refused` | Attributable refusal `OP_MoneyOnCorpse` | `transport_accepted` / open + reply | No | `eqemu:zone/corpse.cpp@cd66dd0a6:57-66` |
| `loot` | `unknown` / `attribution_ambiguous` | Prior open and defensive close both timed out, with open still unanswered. Window lasts until zone-in, no deadline. | `transport_accepted` / open and cleanup close if already sent, excludes reply | Yes | [Loot reply][outcome-loot-reply], [loot drain][outcome-loot-drain] |
| `loot` | `unknown` / `no_server_evidence_within_window` | Open or command evidence deadline elapsed | `transport_accepted` / owned rows, including defensive close if already sent | If sent | [Loot drain][outcome-loot-drain], [tracker][outcome-expire] |
| `merchant_open` | `refused` / `entity_not_received` | Missing spawn | — | No | [Entity check][outcome-entity] |
| `merchant_open` | `refused` / `entity_dead` | Dead spawn | — | No | [Entity check][outcome-entity] |
| `merchant_open` | `refused` / `entity_out_of_range` | Beyond 30 units | — | No | [Dispatch][outcome-dispatch] |
| `merchant_open` | `confirmed` / — | Attributable same-NPC `OP_ShopRequest`, command 1 | `server_merchant_open` / request + echo | No | `eqemu:zone/client_packet.cpp@cd66dd0a6:14667-14698` |
| `merchant_open` | `refused` / `server_refused` | Attributable same-NPC `OP_ShopRequest`, command other than 1 | `transport_accepted` / request + reply | No | `eqemu:zone/client_packet.cpp@cd66dd0a6:14638-14690` |
| `merchant_open` | `refused` / `busy_merchant` | Awaited open already parked | — | No | [Merchant drain][outcome-shop] |
| `merchant_open` | `unknown` / `attribution_ambiguous` | Same-NPC `OP_ShopRequest` also fits unanswered request | `transport_accepted` / outbound request only | No | [Open correlation][outcome-open] |
| `merchant_open` | `unknown` / `no_server_evidence_within_window` | No attributable reply by deadline | `transport_accepted` / outbound request if sent | No | [Awaited outcome][outcome-await] |
| `merchant_open` | `unknown` / `tracking_lost` | Reply tracker reaped on zone change or response channel closed | `transport_accepted` / outbound request if sent | No | [Awaited outcome][outcome-await] |
| `merchant_close` | `unknown` / `no_server_receipt_in_protocol` | No correlated close receipt. Native may reopen. | `transport_accepted` / outbound `OP_ShopRequest` command 0 | No | `eqemu:zone/client_packet.cpp@cd66dd0a6:14589-14708` |
| `buy` | `refused` / `inventory_revision_required_or_stale` | Missing inventory or revision mismatch | — | No | [Dispatch][outcome-dispatch] |
| `sell` | `refused` / `inventory_revision_required_or_stale` | Missing inventory or revision mismatch | — | No | [Dispatch][outcome-dispatch] |
| `inventory_move` | `refused` / `inventory_revision_required_or_stale` | Missing inventory or revision mismatch | — | No | [Dispatch][outcome-dispatch] |
| `buy` | `refused` / `merchant_revision_required_or_stale` | Missing or stale merchant revision | — | No | [Dispatch][outcome-dispatch] |
| `sell` | `refused` / `merchant_revision_required_or_stale` | Missing or stale merchant revision | — | No | [Dispatch][outcome-dispatch] |
| `buy` | `refused` / `merchant_closed` | No open merchant | — | No | [Dispatch][outcome-dispatch] |
| `sell` | `refused` / `merchant_closed` | No open merchant | — | No | [Dispatch][outcome-dispatch] |
| `buy` | `refused` / `catalog_slot_not_received` | Catalog slot absent | — | No | [Dispatch][outcome-dispatch] |
| `buy` | `refused` / `busy_inventory` | Awaited buy already parked | — | No | [Merchant drain][outcome-shop] |
| `buy` | `confirmed` / — | Attributable same-NPC/slot `OP_ShopPlayerBuy` echo | `server_buy_receipt` / prepare + buy + echo | No | `eqemu:zone/client_packet.cpp@cd66dd0a6:14261-14369` |
| `buy` | `refused` / `server_refused` | Empty `OP_ShopEndConfirm` under the regular-merchant refusal rule | `transport_accepted` / prepare + buy, excludes shop end | No | `eqemu:zone/client_packet.cpp@cd66dd0a6:14144-14256` |
| `buy` | `unknown` / `attribution_ambiguous` | Echo or shop end ambiguous outside the Parcel exceptions | `transport_accepted` / prepare + buy, excludes reply | Yes | [Buy correlation][outcome-buy] |
| `buy` (Parcel shop end) | `unknown` / `attribution_ambiguous` | Empty shop end during possible Parcel engagement, without legacy buy, legacy-buy overflow, or own shop end | `transport_accepted` / prepare + buy, excludes shop end | No | [Buy correlation][outcome-buy] |
| `buy` (Parcel retry) | `unknown` / `attribution_ambiguous` | Echo shared only with a kept Parcel-exception key. Current engagement irrelevant. No legacy buy outstanding or overflow. | `transport_accepted` / prepare + buy, excludes echo | No | [Buy correlation][outcome-buy] |
| `buy` | `unknown` / `no_server_evidence_within_window` | No attributable reply by deadline | `transport_accepted` / prepare + buy if sent | If sent | [Awaited outcome][outcome-await] |
| `buy` | `unknown` / `tracking_lost` | Reply tracker reaped or response channel closed | `transport_accepted` / prepare + buy if sent | If sent | [Awaited outcome][outcome-await] |
| `sell` | `refused` / `item_not_in_slot` | Source slot absent at dispatch (no recheck at drain) | — | No | [Dispatch][outcome-dispatch] |
| `inventory_move` | `refused` / `item_not_in_slot` | Source slot absent, including move recheck at drain | — | No | [Dispatch][outcome-dispatch], [move drain][outcome-move] |
| `sell` | `refused` / `quantity_exceeds_stack` | Quantity exceeds received stack | — | No | [Dispatch][outcome-dispatch] |
| `sell` | `confirmed` / — | Attributable same-NPC/slot `OP_ShopPlayerSell` success echo | `server_action_receipt` (`action: sell`, `detail: merchant_sold`) / prepare + sell + echo | No | `eqemu:zone/client_packet.cpp@cd66dd0a6:14556-14579` |
| `sell` | `refused` / `sell_vetoed` | Attributable sell echo, slot −1, quantity and price zero | `transport_accepted` / prepare + sell + veto echo | No | `eqemu:zone/client_packet.cpp@cd66dd0a6:14419-14426` |
| `sell` | `unknown` / `attribution_ambiguous` | Echo shared with another sell, or shop end with unanswered sells or overflow | `transport_accepted` / prepare + sell, excludes reply | Yes | [Sell correlation][outcome-sell] |
| `sell` | `unknown` / `tracking_lost` | Shop end of any payload with no unanswered sell or sell overflow | `transport_accepted` / prepare + sell, excludes shop end | Yes | [Shop end][outcome-shop-end], `eqemu:zone/worldserver.cpp@cd66dd0a6:3680-3694` |
| `sell` | `unknown` / `no_server_evidence_within_window` | No attributable reply by deadline | `transport_accepted` / prepare + sell | Yes | [Sell expiry][outcome-sell-expire] |
| `inventory_move` | `unknown` / `no_server_receipt_in_protocol` | Move applied locally, no attributable resync before settlement | `transport_accepted` / outbound `OP_MoveItem` | No | [Move drain][outcome-move] |
| `inventory_move` | `refused` / `server_refused` | Attributable resync of all expected slots | `transport_accepted` / move + per-slot `OP_ItemPacket` token and restore (`OP_ItemPacket` or `OP_DeleteItem`) | No | `eqemu:zone/inventory.cpp@cd66dd0a6:2238-2331` |

A few outcomes are shared across operations after admission. Fences use the first terminal
outcome that wins. Pending work may have no outbound packet yet, even after claim.

| Operations affected | Terminal status / reason | Evidence or trigger | `evidence.kind` / `evidence.packets` | Sets relog block? | Source |
| --- | --- | --- | --- | --- | --- |
| Eligible queued commands | `refused` / `dispatch_timeout`, `network_mailbox_busy`, or `stale_zone_epoch_before_dispatch` | Claim misses deadline, mailbox stays busy, or claim sees wrong epoch | —, or `attack_off_not_sent` / `[]` on off refusal | No | [Claim polling][outcome-poll], [dispatch][outcome-dispatch] |
| Eligible unclaimed commands | `refused` / `not_ready`, `dead`, or `zone_epoch_changed` | Readiness, death, or epoch fence wins before claim. An `attack_off` is refused here only `not_ready`; a zone fence makes it `stale_zone_epoch_before_dispatch`, and death does not fence it | —, or `attack_off_not_sent` / `[]` on off refusal | No | [Fences][outcome-fence] |
| Eligible claimed commands | `unknown` / `not_ready`, `dead`, or `zone_epoch_changed` | Readiness, death, or epoch fence wins after claim | `transport_accepted` / owned rows so far | Buy, sell, loot if sent | [Fences][outcome-fence], [retirement][outcome-retire] |
| Ordinary unclaimed commands | `refused` / `lifecycle_pending` | Lifecycle starts | — | No | [Fences][outcome-fence] |
| Queued `move_for`, `goto`, `attack`, or replaced camp request | `refused` / `superseded_by_safety_command` | Stop, off, or mailbox replacement wins before claim | — | No | [Admission][outcome-admission], [camp toggle][outcome-camp-toggle] |
| Claimed `move_for` or `attack` | `unknown` / `superseded_by_safety_command` | Priority stop or off wins before settlement | `transport_accepted` / owned rows so far | No | [Admission][outcome-admission] |
| Tracker-backed network commands | `unknown` / `tracking_lost` | Unclassified local tracker refusal | `transport_accepted` / owned rows if any | Buy, sell, loot if sent | [Tracker translation][outcome-tracker] |

#### Admission refusals

These return HTTP 409 and a terminal `refused` receipt with `admitted: false`.
No packet is sent and no relog block is set. Evidence is absent, except for
`attack_off_not_sent` with `packets: []` on an `attack_off` refusal.
HTTP errors without a new receipt are listed under [HTTP control](#http-control).

| Reason | Condition |
| --- | --- |
| `stale_session` | Session ID differs |
| `stale_zone_epoch` | Zone epoch differs |
| `invalid_operation` | Accepted JSON shape, invalid operation fields |
| `not_ready` | Admission closed, or unready for a non-priority command |
| `dead` | Dead, except stop, attack-off, and camp start or toggle |
| `busy_merchant` | Merchant class has a live command |
| `busy_inventory` | Inventory class is live, loot still owns its execution, or relog block is set |
| `busy_same_kind` | Outstanding target, ordinary say, or tell of the same kind |
| `lifecycle_pending` | Lifecycle live, except stop, attack-off, and the camp toggle |

[outcome-dispatch]: ../crates/eqoxide-headless/src/runtime.rs#L947
[outcome-entity]: ../crates/eqoxide-headless/src/runtime.rs#L1520
[outcome-target]: ../crates/eqoxide-net/src/action_loop.rs#L2375
[outcome-attack]: ../crates/eqoxide-command/src/combat.rs#L359
[outcome-off]: ../crates/eqoxide-headless/src/runtime.rs#L548
[outcome-camp-toggle]: ../crates/eqoxide-command/src/lifecycle.rs#L21
[outcome-camp]: ../crates/eqoxide-net/src/gameplay.rs#L258
[outcome-camp-tracker]: ../crates/eqoxide-command/src/actions.rs#L286
[outcome-end]: ../crates/eqoxide-headless/src/runtime.rs#L531
[outcome-loot-reply]: ../crates/eqoxide-net/src/packet_handler.rs#L3310
[outcome-loot-drain]: ../crates/eqoxide-net/src/gameplay.rs#L356
[outcome-expire]: ../crates/eqoxide-command/src/actions.rs#L313
[outcome-shop]: ../crates/eqoxide-net/src/action_loop.rs#L2870
[outcome-open]: ../crates/eqoxide-net/src/action_loop.rs#L1158
[outcome-await]: ../crates/eqoxide-headless/src/runtime.rs#L1549
[outcome-buy]: ../crates/eqoxide-net/src/action_loop.rs#L1016
[outcome-move]: ../crates/eqoxide-net/src/action_loop.rs#L3105
[outcome-sell]: ../crates/eqoxide-net/src/action_loop.rs#L1316
[outcome-shop-end]: ../crates/eqoxide-net/src/action_loop.rs#L1389
[outcome-sell-expire]: ../crates/eqoxide-net/src/action_loop.rs#L1288
[outcome-poll]: ../crates/eqoxide-headless/src/control.rs#L704
[outcome-fence]: ../crates/eqoxide-headless/src/control.rs#L545
[outcome-retire]: ../crates/eqoxide-headless/src/control.rs#L959
[outcome-admission]: ../crates/eqoxide-headless/src/control.rs#L1273
[outcome-step]: ../crates/eqoxide-headless/src/runtime.rs#L609
[outcome-supersede]: ../crates/eqoxide-headless/src/runtime.rs#L461
[outcome-halt]: ../crates/eqoxide-headless/src/runtime.rs#L569
[outcome-goto]: ../crates/eqoxide-headless/src/runtime.rs#L162
[outcome-validate]: ../crates/eqoxide-headless/src/control.rs#L181
[outcome-face]: ../crates/eqoxide-headless/src/runtime.rs#L409
[outcome-heading-send]: ../crates/eqoxide-net/src/action_loop.rs#L3709
[outcome-tracker]: ../crates/eqoxide-headless/src/runtime.rs#L892

### Known windows

- A merchant receipt and the snapshot with its inventory or merchant change travel on separate
  channels. A confirmed receipt can precede publication of the new revision.
- **Unattributable loot, buy and sell replies** (central-6ly1.7). Their replies carry no request token, so these end `unknown` / `attribution_ambiguous`:
  - a v2 `loot` answered (opened or refused) after an earlier open (legacy or v2) timed out and its defensive close timed out too, in the same zone. That open's late reply would look the same (design A2.1). If the server acks the defensive close, or the late reply arrives during it, nothing of that open is still in flight, so there is no window. A zone change ends the window;
  - a v2 `buy` whose echo matches a UI buy of the same merchant and slot sent in this zone and not yet answered by its own echo, or whose `OP_ShopEndConfirm` arrives while any UI buy is unanswered. A late echo has no time bound, so a UI buy stays unanswered until its echo or a zone change. A silently refused UI buy (lore conflict, no room, level) therefore leaves later v2 buys of that merchant and slot `unknown` for the rest of the zone. Past 32 unanswered UI buys in a zone, every v2 buy is `unknown` until the zone changes.
  - a v2 `sell` whose echo matches an unanswered UI or v1 sell in the same zone. For a successful echo the key is merchant and slot. For a slot-`-1` veto, any unanswered sell to that merchant could explain it. A shop end is ambiguous while any UI or v1 sell is unanswered. After more than 32 unanswered sells, every otherwise matching tagged sell reply is ambiguous until the zone changes.
  The reply is then not listed as the command's evidence. Ambiguity is judged when the reply arrives.
- **Silently dropped merchant closes.** A later `merchant_open` for the same NPC may end
  `unknown` / `attribution_ambiguous` until the zone changes. The open reply carries only
  the NPC ID, so the client cannot tell whether it answered the earlier close. This does
  not set the relog flag or prevent a later buy from being refused by an empty shop end.
- **Parcel merchant buy exceptions.** A Parcel-tab or unknown-tab open marks the client as
  possibly engaged with a Parcel merchant. Opening a regular merchant leaves that state set.
  Native sets engagement through `SendBulkParcels` at
  `eqemu:zone/client_packet.cpp@cd66dd0a6:14693-14704` and `eqemu:zone/parcels.cpp@cd66dd0a6:31-34`.
  The ordinary-open path has no clear. Native clears engagement in `SendMerchantEnd`
  (`eqemu:zone/client.cpp@cd66dd0a6:13276-13286`), cancel-trade
  (`eqemu:zone/client_packet.cpp@cd66dd0a6:4345-4348`), or the prune handler
  (`eqemu:zone/worldserver.cpp@cd66dd0a6:3680-3694`). The client clears its engagement
  on `OP_ShopEndConfirm` and at zone-in. Native initializes it to false when constructing
  the new Client (`eqemu:zone/client.cpp@cd66dd0a6:686`). V2 `merchant_close` sends
  `OP_ShopRequest`, so it does not clear it.
  - An empty shop end during retained Parcel engagement settles the buy
    `unknown` / `attribution_ambiguous` without a relog block if no UI or v1 buy or
    client `OP_ShopEnd` is unanswered. UI buy history overflow also disables the
    exception. In a v2-only session, the
    buy could have succeeded only if that shop end came from a parcel prune, which requires
    the non-default prune rule and the world timer below.
  - After that outcome, no later v2 buy of the same merchant and slot can confirm while the
    key is kept. If an echo arrives while a retry is outstanding and the only competing
    key is from the Parcel exception, the retry also ends `unknown` /
    `attribution_ambiguous` without a relog block if there is no unanswered UI or v1 buy or
    overflow. Current engagement does not matter: the kept key's buy could only have succeeded
    through the prune, and the shop end that answered it also cleared engagement, so a retry
    at a regular reopen is still the exception. One unanswered key remains after that
    shared echo. A matching echo with no pending buy of that key clears one kept entry.
    A zone change clears them all. A shop end does not clear keys. Parcel keys are tracked
    individually, so distinct unanswered Parcel buys do not affect fresh slots.
    Late server packets still update inventory and coin. Terminal receipts stay `unknown`.
    Chat text does not decide attribution.
- **Parcel-prune shop end for sell.** With `Parcel:EnableParcelMerchants` (default true) and
  `Parcel:EnablePruning` (default false), the 24-hour world prune timer can produce an empty
  `OP_ShopEndConfirm` while a v2-only sale is pending. The sale remains
  `unknown` / `tracking_lost`, keeps its key unanswered, and blocks until relog.
  The server rules are at `eqemu:common/ruletypes.h@cd66dd0a6:1165-1168`.
  The timer and broadcast are at `eqemu:world/main.cpp@cd66dd0a6:139-140` and
  `eqemu:world/main.cpp@cd66dd0a6:393-404`. The zone response is
  `eqemu:zone/worldserver.cpp@cd66dd0a6:3680-3694`.
- **Attack attribution under packet loss** (central-6ly1.7, carried in central-6ly1.7.1). `confirmed` on `attack` means "the first attributable swing, with no loss observed". It is not proof against loss the client cannot detect. Use `ack_to_swing_ms` and `loss_since_on` in the evidence, or an independent observer, to judge a receipt. The client cannot close these cases. The first two need a lost packet at the end of a burst (tail loss), where no later packet exposes a gap:
  - a swing the server sent just before it handled the on is lost and resent more than 400 ms after the on's ACK;
  - a riposte notice is lost while its counter-hit arrives, and the resend comes after the 250 ms hold.
  - the zone server stalls for more than 400 ms between receiving the on and its next `Client::Process`, and a swing of the previous attack comes in that stall.
  In each case the attack can be `confirmed` by a swing it did not cause.
- **What attack confirmation covers.** It covers only the first target bound when the on was sent, and only the first attributable swing. Swings that resume after a retarget (for example on a respawn) belong to no receipt: a script cannot tell from receipts that they resumed. A short attack can also end without confirmation. The swing is not taken within 400 ms of the on's ACK, so an attack turned off before a later swing ends `unknown` / `superseded_by_safety_command`. Stack observed this on its routine journey, whose only swing came about 160 ms after the on.
- **A first swing that kills its target** ends the evidence window before the 250 ms riposte hold is over, because the target's deletion arrives first. That attack ends `unknown` / `no_server_evidence_within_window` although it did attack. A script that kills a mob in one hit sees this.
- The explicit v2 `respawn` and `cross_zone` operations arrive with their
  own operation work. The existing automatic crossing and v1 respawn retain their behavior.
- **A goto's rest update is found by ownership** (central-6ly1.4). If another movement command
  starts before the stop flush is sent, the goto completes at once with `rest_update: null`,
  `rest_update_missing: "superseded"` and `superseded_by` naming that command: the new motion keeps
  the body moving, so the stop never reaches the wire. A goto that ends while the body is still in
  the air sends its rest on landing, and the 1 s wait runs from there.
- **A goto that is already within tolerance can supersede a running motion.** It completes at
  once with `rest_update: null`; the stop flush that follows belongs to the superseded command,
  whose completion (`superseded`) does not name it either.
- **A drop deeper than the controller's ground probe** (about 199 units) reads to the controller as
  no floor. It keeps the body at the edge instead of walking it off, and a goto there ends
  `blocked`.
- **A goto that ends while already at rest sends a second rest at the same position.** Its stop
  flush owed none: the rest went out when the body stopped, during the goto. So the end asks for
  one more. `goto blocked` is the usual case, and so is any goto that ends after the body stopped,
  against a wall or held. The second row's trace reason is `rest_requested`; the wire bytes are an
  ordinary rest's. The completion names only that one. The census `goto blocked` phase shows both.
- **`face` and `moving`** are decided at dispatch, against the host's running motion, so a
  `face` admitted while a goto runs is refused, and one admitted just after a goto ended is not.
  A face right after a goto waits behind that goto's stop flush.
- The transport currently always retains a reliable app packet in its retransmit window.
  A local queue-capacity refusal and its `partial_send` result are part of reliable
  send-window capacity work.

State contains one published revision, native geometry digest, network tick/inbound/link ages,
predicted feet position, vitals, inventory and catalog revisions. The roster is received knowledge
within 500 units of the predicted position, nearest first (ties by spawn ID) and capped at 256.
Each entity carries `distance` from that position, `heading` and the nine `equipment` material IDs
as received. Every range check on a command measures from the self position in the last published
state, so a script reads the origin the host decides with. The entity's position is its current one,
which can have moved since that publication. Ordinary commands are not admitted until a publication
has shown a self position.
`complete:false` discloses that it is not an authoritative world roster; truncation is separate.
LOS is a local static native-map query. Unknown instance ID is null. Inventory includes local
prediction and does not prove a save.

Beside the prediction, `self` carries what the server said:
- `server_position`: the last position the server asserted for self, or null. Its fields are
  `position` (feet datum), `heading`, `source` and `at_ms`. `source` is one of:
  - `server_spawn`: the self spawn at zone entry;
  - `server_relocation`: a bind respawn in this zone, or a same-zone teleport, with the heading the
    packet carried. A bind into another zone is recorded by that zone's self spawn;
  - `server_correction`: a self position update more than 12 units from the client's mirrored
    position in the horizontal plane, the test that increments `corrections.count`;
  - `server_update`: any other self position update.

  The server does not echo a client's ordinary movement back to it, so in normal play this field
  holds the last server-originated placement, not the latest step. Cleared at zone entry, and null
  until the server's `OP_NewZone` for that zone arrives (the self spawn comes first). The host also
  waits for it before loading geometry and placing the body.
- `corrections`: `count` for the session, and `last` (`from`, `to`, `at_ms`), which is cleared at
  zone entry.
- `level`.
- `mana` and `endurance`, each `{value, max, known}`. Mana `max` is the highest mana the client
  has observed, which can be below the true maximum early in a session. `endurance.confirmed` is true once a server
  update has arrived.
- `xp`: `{pct}`, progress through the current level as the server reports it.
- `buffs`: `{slot, spell_id, ticks_remaining}`. `ticks_remaining` is the count in the last buff
  packet, not a live countdown. A negative value is a non-countdown buff, such as permanent
  (-1000) or an aura.
- `skills`.
- `dead`.
- `killer`: `{id, name}` after a death. `id` comes from the death packet and is kept even when
  `name` is unknown, in which case `name` is null. A self-inflicted death names the player.

Each received `OP_Damage` is also published as a `combat` event: `record_id` (monotonic),
`zone_epoch`, `source_id`, `target_id`, `source_name` and `target_name` (resolved when the packet
arrived, null if unknown then), `amount` (the damage on a `hit`, else 0), `spell_id` (null for melee),
`damage_type` (EQEmu's raw damage-type code, not a skill ID) and `result`. `result` is one of `hit`, `miss`, `block`, `parry`, `riposte`, `dodge`,
`invulnerable`, `rune`, `landed` (a spell action with zero damage) or `other`. A death of self is
published once as `died`, with the same `killer` and the session's `death_count`.

Anything lost before the host forwards it is reported as `source_events_dropped` with `source` and
`count`, so no loss is silent. The host forwards every 20 ms tick, and the sources are bounded as
follows:
- `game_event`: 200 events;
- `self_echo`: 32 echoes;
- `combat`: 512 records;
- `death`: reported when two deaths fall between two ticks.

### Geometry loading

The host loads a zone's geometry once the server's `OP_NewZone` for it has arrived: the native map,
its digest, the collision build and the region map. The load runs on its own thread, so the host
loop keeps ticking during it. State is still published, signals and a camp already under way are
still handled, and the API still answers. While the first load, or a zone change's load, runs:
- `geometry` is `{"status":"unavailable","reason":"loading_geometry"}` and the phase is `not_ready`;
- there is no collision and no body is placed, so no command moves or turns the body. Admission
  refuses `move_for`, `goto`, `face` and `jump` with `not_ready`, as it refuses every non-safety
  command while not ready. Stop and `attack_off` are still admitted;
- a command admitted before the zone change is settled by its fence: a queued command ends
  `refused` / `zone_epoch_changed`, and a running `move_for` or goto ends `interrupted` /
  `zone_entry`.

A reload within the same zone epoch (the zone name changes without a zone change) keeps the
previous collision and its `geometry` until the new one is installed, so the body is never without
collision. As before geometry moved off the loop, the reload's start ends a running `move_for` or
goto `interrupted` / `not_ready`, without a rest update, and a command queued then ends `refused` /
`not_ready`. Until the swap the session is not ready, because the installed collision is another
zone's: body commands are refused `not_ready` and the body does not step. A reload whose load fails
stays not ready. This is a change from eb68b87, where a reload swapped within one blocked tick and
a failed reload stayed ready on the previous zone's collision.

Readiness always requires the installed collision to be the current zone's, by the frame's snapshot
and by the latest one: the same zone epoch and zone name, and no failed zone entry. If the network
owner begins a zone change just after an install, the host is not ready in that frame, admits
nothing, does not step the body, and the next frame's fence removes the collision.

A result is installed only for the zone it was started for, checked under the collision lock against
the latest snapshot when the result arrives: the same zone epoch, the same non-empty zone name, and no failed zone
entry. When the zone changes or is renamed while a load runs, that load is abandoned. The new
zone's load starts once its `OP_NewZone` arrives. A late result for the departed zone is never
installed, not even for one tick, and not even for a zone-in to the same zone. A zone entry that
fails after `OP_NewZone` clears the zone name without a new epoch. Its load is abandoned and
`geometry` becomes `{"status":"unavailable","reason":"zone_entry_failed"}`.

A load that has not returned within `MAP_LOAD_DEADLINE` (60 s) ends the session with
`map_load_timeout`, even if its result arrives in the same tick: past the deadline a result is no
longer read, and a result received after it is dropped. 4 abandoned loads whose reads are still blocked (`MAP_LOAD_OUTSTANDING_LIMIT`) do the
same at once (see [Build and launch](#build-and-launch)). A session that has begun logging out, or
whose network session ended, abandons its load, and that load's deadline no longer applies.

### Self-position updates

The client streams `OP_ClientUpdate` at most every 280 ms while moving and every 1300 ms
otherwise. On the first physics step that shows the body at rest after it moved, it attempts one
update with the resting position, zero delta and animation 0, outside that throttle. The attempt
follows that step by one network tick (nominally 10 ms). A `stop` that arrives after the host has
drained commands for a tick waits for the next 20 ms step, so it can take two steps to show.
The rest decision is made per physics step, not per network tick. A step that covers at most
0.01 units is at rest; one over 0.1 units is motion that makes the next stop immediate. Rest updates
for a creep or a turn in place come no closer than 280 ms apart. While a server correction
is waiting for the controller to apply it, no rest update is sent. While the body is airborne
(the controller's airborne tracking: a jump, an auto-hop or a fall, not swimming, climbing or
levitating) no rest update is sent either; it goes out on the first resting step after the
landing ([No rest update in mid-air](#no-rest-update-in-mid-air)). The graphical client does not
publish the step signal or the airborne flag, and keeps the plain cadence.

A `face` command's heading update (reason `heading`) is the one update outside that spacing. It
goes out on the next network tick, owned by the face, unless the last update said moving or the
body moved since (the stop flush goes first, so a heading never stands in for another command's
stop), and not while the body is airborne or a correction is unadopted. It replaces a rest that
only a drift or the turn itself made due: it is the same zero-delta, animation-0 update at the same
position. A `goto` owns its moving updates and the rest at its end, as `move_for` does. When a goto
ends with no rest owed by the flush, it asks for one rest, sent on the next network tick on the
same terms as any rest, and owned by the goto. The request is tagged with the physics step that
published it. The network owner acts on it only from a view snapshot of that step or a later one,
so a rest built from an older step is never sent for the goto or relabelled as its own. That
older step might be another command's stop, or the grounded take-off before a jump. A later
snapshot is accepted, not only the same one, because the request must survive the steps of an
airborne stretch until the landing. `self.motion_active` is true while
a `move_for` or a `goto` runs.

`self.last_position_send` is the last update the client attempted, or null before the first:
`sequence` (the wire sequence), `position` (feet datum; the wire z is 3.1 units higher),
`delta` and `animation` exactly as sent, `heading` in the state's convention, `reason`
(`moving`, `keepalive`, `rest`, `correction` or `heading`), `sent_at_ms`, `age_ms`, and
`delivery_confirmed:false`. The update is an unreliable datagram; this proves the attempt, not
receipt. A packet-trace row of an outbound `OP_ClientUpdate` carries the same reason in
`fields.reason`, except a rest a finished goto asked for, whose row says `rest_requested` while
`last_position_send.reason` says `rest`. Top-level `clock_ms` is the host's monotonic clock, starting just after the control
port is bound; every
`*_at_ms` field uses it.

`GET /v2/player/events?after=SESSION:CURSOR&wait=5` long-polls for at most 5 seconds. Use the
state's `event_cursor` verbatim. Gaps are explicit; reread state and outstanding commands after one.
Each event is `{cursor, at_ms, event}`, and the buffer keeps the newest 32 768. State publication is
not an event, so an idle long-poll waits its full timeout. Read state with `GET /v2/player/state`.
State's `clock_ms` is read when the state is read, so no `*_at_ms` is newer than it.
Received chat (including NPC say) carries packet provenance; other game events are labeled client events.
Outbound local messages are not receipt evidence. `received_self_echo` records a server-returned
self message with channel/sender/text and `recipient_delivery_confirmed:false`; it does not confirm
delivery to another player. Legacy self-echo filtering remains unchanged. Received spawn class is exposed as nullable `class_id`.

### Waiting for a predicate

`POST /v2/player/wait` with `{"timeout_ms":N,"until":NODE}` holds the request until `NODE` is
decided or `timeout_ms` (1-120 000) passes. A held request is parked on a reply channel: it costs
no API worker, so a two-minute wait does not slow other routes.

**Leaves.**
- `{"command":"ID","status":[...]}`, `{"command":"ID","terminal":true}` or
  `{"command":"ID","completed":true}`, the last optionally with `"result":"arrived"`.
- `{"event":{"kind":"...","FIELD":VALUE,...},"after":"SESSION:N"}`. Fields match by top-level
  equality; numbers compare by value, so `90` matches `90.0`.
- `{"state":{"pointer":"/json/pointer","OP":VALUE}}`, where `OP` is `eq`, `ne`, `lt`, `le`, `gt`,
  `ge`, `exists` or `within` (`{"point":[x,y]|[x,y,z],"radius":R}`, 2-D when the point has two
  coordinates). `lt`, `le`, `gt` and `ge` take a number. A missing pointer or a type mismatch is
  false, except for `exists`. The pointer reads the same object `GET /v2/player/state` returns,
  including `session`, `zone_epoch` and `revision`. Four keys are refused with 400, because the
  state computes them when it is read and no deadline can date them:

  | Refused pointer | Why | Instead |
  | --- | --- | --- |
  | `/event_cursor` | The newest cursor at read time | Wait on an event leaf; read `/v2/player/state` after the wait |
  | `/clock_ms` | The clock at read time | Use `timeout_ms`; read `/v2/player/state` after the wait |
  | `/transactions_blocked_until_relog`, `/transactions_blocked_by` | They follow a claim's own state, which changes outside the journal | Wait for the transaction command's `terminal` receipt, then read `/v2/player/state` |
- `{"all":[...]}` and `{"any":[...]}` combine nodes.

**What each leaf can miss.**
- *State leaves are level-triggered.* Each is evaluated against the state current when it is
  checked. A state that came and went between two checks can be missed. A `timeout` for a
  predicate with a state leaf says so in `notes`. Put anything a script must not miss in a
  command or event leaf.
- *Command leaves read the receipt.* A terminal status and a completion are written once and
  cannot be missed. A `status` list that names a non-terminal status (`accepted` or `sent`) is
  level-triggered: it is matched against the current status only, and a `timeout` for it says so
  in `notes`. A terminal status outside the list makes the leaf `impossible` at once, so a wait
  for `sent` on a command that went from `accepted` to `refused` does not time out. To learn
  whether a command was sent, wait for `terminal` and read the receipt's evidence. A `completed`
  whose `result` differs is also `impossible`, as is `completed` on a terminal receipt that owes
  no completion.
- *An unknown command ID keeps waiting:* the command may be submitted after the wait starts. If
  the wait times out, `unknown_commands` lists every ID not admitted before the deadline, and
  `notes` names them. An evicted receipt is not unknown: it keeps its final status, when it was
  set, and its completion's `result`, so every command leaf is decided from it exactly as from the
  full receipt. A matched evicted receipt appears in `matches` as
  `{"id","status","reason","expired":true}`.
- *Event leaves are cursor-based.* An event leaf with `after` reads every event after that cursor.
  Without `after` it starts at the newest event when the wait is registered, after the body is
  read. An event the host publishes before then is not seen. To wait for a command's later
  events, pass the `event_cursor` of its PUT response (also in `ctl command` output) as `after`:
  that is the cursor of the command's own admission event, so every event after admission
  counts. To include the admission event itself, pass a cursor read before the PUT. If the buffer
  has evicted events after a leaf's position before the wait read them, the result is `gap` (the
  wait cannot tell whether they came before its deadline), and `gap_after` gives the cursor to
  resume from after rereading state. An `after` from another session is `impossible`; one from
  this session's future is 400.
- Ties count: an event, receipt change or state published at the deadline's exact nanosecond is
  before it. A status's time is when the receipt reached it: `sent` restated with new evidence
  keeps the time it became `sent`.
- Nothing published after the deadline counts, and no event published before it is skipped:
  the wait reads the whole buffer up to the deadline before it answers `timeout`. Events,
  receipt changes and state publications are compared with the deadline to the nanosecond on the
  control clock. A state leaf for which the wait saw no state published before the deadline (a
  very short timeout) stays undecided, so the result is `timeout`.
- A `timeout`'s `cursor` and `state.event_cursor` stop at the deadline, so a wait chained from
  them reads every later event. Other results carry the newest cursor.
- A client that goes away frees its wait at once.

| Node | `satisfied` | `impossible` | `gap` | otherwise |
| --- | --- | --- | --- | --- |
| `all` | Every child satisfied | Any child impossible | Any child gap | pending |
| `any` | Any child satisfied | Every child impossible | No child pending, any child gap; once the deadline has passed and the wait has read up to it, any child gap | pending |

**Response.** HTTP 200 with
`{"result":"satisfied"|"timeout"|"impossible"|"gap","at_ms","state","matches","cursor","detail"}`
plus `notes` and `unknown_commands` on a timeout and `gap_after` on a gap. `state` is the full
state the predicate was decided against, with its `zone_epoch` and `revision`: the newest one
from before the deadline, or the newest one if the wait saw none from before it. Each `matches`
entry is `{"path","command","status"}` or `{"path","event","cursor"}`. `status` is the status that
satisfied the leaf; `command` is the receipt as read when the reply was built, which may be later than `status` and can have moved
on from a non-terminal status. The top-level `cursor` is the newest event cursor; to
chain waits without skipping events, pass a matched event's own `cursor` as the next `after`.

**Limits.** Each is a 400 `invalid_predicate` before any evaluation, except the last.

| Limit | Value |
| --- | --- |
| Body | 8 KiB, read within 1 s |
| Nodes | 32 |
| Depth | 3 |
| Children per `all` or `any` | 1-8 |
| JSON Pointer | 1-128 bytes, not the root |
| `timeout_ms` | 1-120 000 |
| Concurrent waits | 16; the 17th gets 429 `wait_limit_reached` |

Waits are evaluated on one `wait-eval` thread, never on the host loop or an API worker. Each
check takes the journal lock once for all waits and copies only handles: one state `Arc`, a
status summary per distinct command ID (at most 16 waits × 28 leaves = 448), and at most 256
event `Arc`s; command IDs are hashed before the lock is taken. A wait that must read further back
than 256 events takes the lock again for each further 256, with the API and host free between
takes. A finished wait takes the lock once more: it copies a handle to each of its distinct
matched receipts (at most 28; no receipt is copied under the lock) and, for a timeout, finds the
deadline's cursor by a binary search of the buffer. Replies are written from the shared state handle without
copying the state, and sent in 64 KiB pieces; the wait keeps its slot until its reply has been
read, so slow readers cannot hold more than 16 replies. The committed
stress test holds 16 maximal waits against a 70 KB state and 1000 events/s and bounds cheap
request latency, host-tick lateness and work, and `publish_state` at 5 ms each, and one journal
take at 1 ms. That 5 ms is the bound under the test's setup (a debug build in the pinned
container) with `scripts/check-headless-crates` allowing three attempts, not a hard real-time
guarantee. The script runs the same load with no waits beside it and prints both, and says so
when a pass needed a retry.

### Packet trace

`GET /v2/player/packets?after=N&limit=L&opcode=NAME&command=ID&raw=1` uses the same bearer
token as state, commands, and events. Each session automatically keeps its newest 20,000
application packets from zone connections, including zone entry. Start with `after=0`, then
pass the response's `next` as `after` on the next request with the same filters. The cursor
is a number without a session ID. Reset it to 0 when the state's `session` changes.
The response pages in increasing `n` order. `limit` defaults to 500 and accepts 1–2000.
`opcode` matches the exact trace name, such as `OP_TARGET_MOUSE`. `command` matches the
command ID from the command URL. Unknown query parameters return HTTP 400.
`gap:true` means some indices after `after` were evicted, regardless of filters.

Each row has a delivery index `n`, capture time `at_ms` on the state's `clock_ms`
clock, direction `dir` (`in` or `out`), numeric `opcode`, `opcode_name`, `len` in bytes
including the opcode, `reliable`, `wire_seq`, `command_id`, and decoded `fields`.
`wire_seq` is null for unreliable packets. For fragmented packets it identifies the first
outbound fragment or the completing inbound fragment.

Inbound rows carry `arrived_at_ms` on the host clock and a session-wide `arrival_n`
assigned when the client reads the datagram from the socket, before reordering. Rows
from the same combined datagram share these values. Fragmented rows use the arrival of
the completing fragment. A retransmit or duplicate of an inbound reliable packet
does not create a second row. A datagram carrying a duplicate still consumes an
arrival index. If the sequence is still buffered, a duplicate can replace the
buffered payload. When the copies differ, the delivered row pairs the later bytes
with the first copy's `arrival_n` and `arrived_at_ms`. Socket reads that produce no
zone row also consume indices. Outbound rows have null arrival fields. Page by `n` and read `arrival_n`
to recover datagram arrival order.

For an inbound reliable row, `acked_at_ms` records when the socket accepts the first
cumulative ACK datagram covering its sequence. For a row awaiting ACK, queuing a
deferred datagram leaves the timestamp null until a successful socket send.
`ack_seq` is the actual sequence on that ACK, and `ack_exact` is true if it equals `wire_seq`. An immediate ACK is sent before the row
is captured, so `acked_at_ms` can be at or before `at_ms`. A missing ACK leaves
`acked_at_ms` and `ack_seq` null and `ack_exact` false. Poll the same cursor range to
check for an ACK on an existing row. Stop waiting if the stream ends before a covering
ACK is sent, since the fields can stay null forever. Outbound and unreliable rows have
the same null ACK fields and false `ack_exact`.

Use `raw=1` to include `payload_hex`, the lowercase hex of the decoded application body
without the opcode. `payload_truncated` is true whenever the body exceeded the retained
512-byte prefix. The 20,000-row ring retains at most 10,240,000 raw payload bytes
(about 9.77 MiB), plus record metadata and allocation overhead. A 2,000-row response
contains at most 2,048,000 hex characters.

Decoded `fields` use raw wire values. Positions are in x/y/z order and keep wire-datum z.
Headings use the raw protocol units.

| Opcode | Direction | Fields |
| --- | --- | --- |
| `OP_ZONE_ENTRY` (0x5089) | Inbound | `entity`, `name`, `position`, `heading` |
| `OP_NEW_SPAWN` (0x6097) | Inbound | `entity`, `name`, `npc`, `hp_percent`, `position`, `heading` |
| `OP_CLIENT_UPDATE` (0x7dfc) | Inbound | `entity`, `position`, `heading` |
| `OP_CLIENT_UPDATE` (0x7dfc) | Outbound | `sequence`, `position`, `delta`, `animation`, `heading`, `reason` |
| `OP_TARGET_COMMAND` (0x58e2) | Both | `target_id` |
| `OP_TARGET_MOUSE` | Outbound | `target_id` |
| `OP_DAMAGE` (0x6f15) | Inbound | `target`, `source`, `type`, `spell`, signed `damage` |
| `OP_MOB_HEALTH` (0x37b1) | Inbound | `entity`, `percent` |
| `OP_DELETE_SPAWN` (0x7280) | Inbound | `entity` |

Outbound `OP_CLIENT_UPDATE` `reason` is why the client sent it: `moving` (the 280 ms throttle
while moving), `keepalive` (1300 ms without another send), `rest` (owed when the body comes to rest
after moving or turning in place: zero delta and animation 0) or `correction` (re-streaming a server correction). It is the sender's own record and
is not on the wire; it matches `self.last_position_send.reason` for the same `sequence`.
Outbound `OP_CLIENT_UPDATE` uses the payload's own 16-bit `sequence` counter.
Its unreliable transport `wire_seq` is null. The `OP_NEW_SPAWN` `npc` byte uses
0 for a player, 1 for an NPC, 2 for a player's corpse, and 3 for an NPC's corpse.
Other opcodes have empty `fields`.

The network owner tags outbound packets emitted by a command drain, including
awaited merchant open and buy. The explicit loot command ID
follows its corpse queue entry and tags the open, item takes, and close. A movement
command tags the position updates it drives, including keepalives while it is active
and the rest update at its end. Correction re-streams and position windows influenced
by multiple motion commands have a null `command_id`, as do unowned position updates,
automatic loot, and inbound packets. Outbound rows record send attempts. Reliable retransmits reuse the original wire bytes and increment
transport counters without adding another application row.

The response's `counters` cover login, world, and zone transport. They come from one
snapshot of the trace. `sent` counts successful UDP sends, including control traffic.
`resent` counts successful repeat sends of datagrams that already reached the socket.
`received` counts UDP datagrams before decoding. `dropped_unretried` counts terminal
send failures, deferred control packets discarded by the queue or at teardown, and
reliable datagrams abandoned at teardown that never reached the socket.
`sequence_gaps` counts runs of missing incoming reliable sequences when they first
appear. Contiguous future packets and later fills of an existing hole keep the same count.

### Loot evidence

Automatic corpse looting and automatic zone-line requests are disabled for CPU sessions.
Only explicit `loot` requests begin looting, including for the character's own kills. The ordinary
flow requests each received corpse catalog slot once, one item at a time. An unacknowledged take
is never retried automatically. A `confirmed` receipt carries `corpse_opened` in `evidence.detail`
and proves the open handshake only. The receipt omits `reason`.
Corpse catalog packets and take acknowledgements never credit player inventory; acquisition needs
a separate server inventory packet, and persistence still needs normal save/relog evidence.

## Limits

Initial qualification covers one dry Qeynos2 route. Dynamic doors, native climb metadata,
automatic route planning/zoning, spells, P2P trade, corpse retrieval and graphical visibility are
outside this POC. Native map v1 is rejected. Missing or invalid collision prevents movement/readiness;
water-data failure is disclosed independently. Geometry uses bounded decompression, model/placement
expansion and grid construction. The runtime never accepts privileged observer facts as perception.
