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
The watchdog can report the exit and stop the process while the host is blocked in map I/O.

`camp` starts the ordinary approximately 30-second camp before logout. Its command ID appears
in the `camped` exit record. `camp_timer_completed_logout_sent` means the client handed the logout
packet to the transport. RoF2 provides no logout acknowledgement.

A zone-entry failure before Ready is `login_failed` with `reason: "zone_entry"`. After Ready,
a failed zone change publishes `zone_failed`. If it loses the session, the client exits.
A server disconnect, GM kick or 15 seconds of link silence can also end the session.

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
- The newest 65 536 terminal receipts are kept in full.
- An older ID answers GET and an identical PUT with 410 `command_id_expired` and its final
  `status` and `reason`. It never runs again.
- A session issues at most 1 048 576 identities. Past that, a new ID gets 503
  `session_id_space_exhausted`. `stop` and `attack_off` each keep a reserve of 1024 more, then get
  503 `safety_reserve_exhausted`.
- A 503 consumes no identity, so the same ID can be retried.
- A refusal at admission returns 409 with the receipt and `"admitted": false`.
- A body sent without `Content-Type: application/json` is 415 and consumes nothing.
- A server's refusal of merchant open, buy, or loot has reason `server_refused`, with
  the server's text in `detail`.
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
- While 64 or more receipts are live (non-terminal), ordinary commands get 503
  `live_command_limit`. `stop` and `attack_off` are still admitted, and count toward the 64.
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

If attack ends first (lease expiry, sit, a halt, zone change), the attack ends `unknown` with `no_server_evidence_within_window`. An explicit `attack_off` before any swing ends it `unknown` / `superseded_by_safety_command`. A renewal is never confirmed, and `target` stays `sent` → `unknown` (`OP_TargetMouse` gets no reply): the confirming swing is the evidence that the target took.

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
`eqemu:zone/inventory.cpp@cd66dd0a6:2238-2310`.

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
| `sell` | `tracking_lost` | Yes, empty shop end | Yes | Yes, see parcel-prune exception below |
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
- The explicit v2 `respawn`, `cross_zone`, `face` and `goto` operations arrive with their
  own operation work. The existing automatic crossing and v1 respawn retain their behavior.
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

### Self-position updates

The client streams `OP_ClientUpdate` at most every 280 ms while moving and every 1300 ms
otherwise. On the first physics step that shows the body at rest after it moved, it attempts one
update with the resting position, zero delta and animation 0, outside that throttle. The attempt
follows that step by one network tick (nominally 10 ms). A `stop` that arrives after the host has
drained commands for a tick waits for the next 20 ms step, so it can take two steps to show.
The rest decision is made per physics step, not per network tick. A step that covers at most
0.01 units is at rest; one over 0.1 units is motion that makes the next stop immediate. Rest updates
for a creep or a turn in place come no closer than 280 ms apart. While a server correction
is waiting for the controller to apply it, no rest update is sent. The graphical client does not
publish the step signal and keeps the plain cadence.

`self.last_position_send` is the last update the client attempted, or null before the first:
`sequence` (the wire sequence), `position` (feet datum; the wire z is 3.1 units higher),
`delta` and `animation` exactly as sent, `heading` in the state's convention, `reason`
(`moving`, `keepalive`, `rest` or `correction`), `sent_at_ms`, `age_ms`, and
`delivery_confirmed:false`. The update is an unreliable datagram; this proves the attempt, not
receipt. Top-level `clock_ms` is the host's monotonic clock, starting just after the control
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
