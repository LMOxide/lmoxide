# LMO client protocol notes

Findings for the shipped client (`Version.txt`: `LMOv1.5@557666`, built 2016-05-23). LMO runs on
Funcom's Dreamworld/N3 engine (the Anarchy Online / Age of Conan / The Secret World lineage),
not on LEGO Universe's engine, so DLU and the LUDevNet docs don't apply.

Status legend: **verified** = observed working against the real client; **static** = read from
the binary only.

## Boot sequence

1. `Launcher.exe` (.NET) reads `ControlHttpPatchAddr` from `LocalConfig.xml`, downloads
   `<control>/lmo_live/LocalConfig.xml` and `PatchInfoClient.txt`, then runs `LMO.exe -verified`.
   We skip the launcher: write `LocalConfig.xml` into the client folder and run `LMO.exe -verified`
   directly (see `tools/dev-run.sh`). **verified**
2. The in-client patcher (`CorePatcher`) fetches `LocalConfig.xml` and `PatchInfoClient.txt` again,
   then walks: GetClientFileList → GetDownloadList → GetRDBHashIndex → PatchRDBHashIndex →
   PatchPacks → ProcessDownloadList → WaitingForSubstanceCaching → PatchingDone. **verified**
3. The login window is a CEF page loaded from `LoginURL`. The page calls `user.login(a, b)`
   (injected by `DWWebHelper.exe`). Alternatively pass `-username X -password Y` on the command
   line for automatic login (`charslot`, `charname` also exist). **verified (command line)**
4. Universe agent (`UniverseAddr`, TCP) → territory manager (PlayerAgent) → game server.

## HTTP patch layout

Relative to `HttpPatchAddr`:

| Path | Content |
|---|---|
| `rdb/full/<md5>` | content-addressed file named by `PatchInfoClient.txt` hashes (download lists, `RDBHashIndex.bin`) |
| `rdb/res/<h[0:2]>/<h[2]>/<h[3:]>` | one RDB resource; `h` = md5 of the *uncompressed* resource (also its local file name, `RDB/<type>/<HASH>.rdbres`) |
| `client/<h[0:2]>/<h[2:]>` | client files from `FileList.bin` (94 shader-cache files missing from the archive; failures are non-fatal) |

- Downloads may be compressed: bodies starting with magic `IOz1`, `IOz2` or `IOg1` are decompressed
  (zlib/LZMA); anything else is stored as-is (`0x48e830`). We serve raw files. **verified**
- `PatchInfoClient.txt` → `DownloadList-CLIENT-Windows32-SSE2DXT-modelQ0=<md5>` selects the
  platform download list. If the local `RDB/DownloadList-Platform.xml` has a different md5 the
  client downloads `rdb/full/<md5>`.
- The archived client lacks ~4,065 listed resources (~430 MB, mostly rdbtype 1010001/1010180).
  The server serves a filtered list. The client rejects it unless counters are consistent:
  per `<ResourceList>`, `ResourceCount` = entries, `DownloadSize` = Σ `size`, `SubstanceCount` =
  entries with rdbtype 1010061; on `<DownloadList>`, `ResourceCount`/`DownloadSize` count unique
  hashes. **verified**
- Funnel tracker: `GET <FunnelTrackerAddr>?category=..&platform=..&action=..`; any 200 is fine.
- Patcher banners: the patcher window (before "Play") loads a hard-coded
  `http://register.minifigures.funcom.com/banner?subscription_id=%u&subscription_flags=%u&language=%s&platform=%s`
  (patched to our `/banner`, see PATCHING.md) and shows each `<Banner ImageURL="…" TargetURL="…"
  DisplayTime="5"/>` of the `<Banners>` answer (`text/xml`) in turn; images are 1920x662 JPEGs
  (a few 1600x551). Live's 2014 answer (Wayback Machine, 2014-11-29) listed five images from
  `http://cdn.funcom.com/lego/patcherbanner/` with empty `TargetURL`s; its last one (2016) only
  `brickagain_en.jpg` (TargetURL `http://www.playminifigures.com/`). Funcom's CDN still serves
  28 of them (2026-11): `brickagain`, `welcome`, `welcome2`, `s14`, `s15` as `_en/_de/_fr/_es`,
  and `thanksgiving`, `stars`, `firstpatch`, `new_membership_rewards`, `nonmember1`,
  `nonmember_2`, `member2`, `member3` (copies in `var/loading-banners/funcom-cdn/`). Every
  recorded request had `subscription_flags=0`; how live chose member or non-member lists isn't known.
  The client keeps the list and images in `<user data>/Funcom/Lego/Banners/PatcherBanners/`
  (Linux: `~/.local/share/…`). `brickagain_*.jpg` is the shutdown notice ("…will be closing on
  September 30th, 2016"). **verified** (Linux client, 2026-11-13)
  The carousel (`IngamePatcher.swf`, `Toolkit.BannerCarousel`): `DisplayTime` is seconds; after a
  manual change it waits `2 x DisplayTime`; clicking a banner opens a non-empty `TargetURL`.
  It has prev/next buttons (`m_PrevBannerButton`/`m_NextBannerButton`, art `ButtonArrowLeft/Right`)
  that the code always hides (`visible = false`; only gamepad L2/R2 and touch swipes change
  banners) and page dots (`m_StateIndicator`, bottom centre, clickable) that never draw. The code
  that runs is `GUIFramework3.swf`'s: it loads first and its `Toolkit` classes win over the
  module SWFs' copies. Its `StateIndicator` creates `Toolkit.StateIndicatorIcon`, an empty
  MovieClip; the dot art (IngamePatcher.swf symbol 117, frames `unselected`/`selected`) is linked
  to `GUI.Patcher.StateIndicatorIcon`, which nothing creates (re-linking the symbol to the Toolkit
  class doesn't help). So live showed neither. The patch server shows the arrows (PATCHING.md);
  the dots stay hidden (user's choice: no dots of our own).

## TCP framing **verified**

```
frame   = u32be len, u32be crc32(body), body        ; len = 4 + body.len()
body    = u32be hlen, RpcHeader (protobuf, hlen bytes), args
```

If bit 31 of `len` is set the frame is a control frame: same crc32 + body layout, body is not
an RPC. The client sends one with body `01` right after game-server authentication (meaning not
yet known; ignoring it works).

`RpcHeader`/`ProtoEndpoint` are in `proto/Util.proto`. `endpoint_id.type` and `caller_id.type`
are a Java-style hash (`h = h*31 + c`) of the endpoint name (e.g. `UniverseInterface` →
`0x0c384054`). `caller_id.instance` carries an identity some handlers check.

## Method IDs

Extracted for every interface by `tools/re/extract_rpc.py` → `data/rpc_methods.json` → generated
constants `lmoxide_net::methods::<interface>::<METHOD>`. Most interfaces use 32-bit hashes; some use
declaration-order indices (`UniverseAgent`, `ClientToGameserverRPC`, `GameserverToClientRPC`).
Receivers (server→client) come from each `*Receiver::DispatchMethod` switch; senders
(client→server) from the index passed to `rpc::Proxy_t::SendMethodInvocation`.

## Argument encoding (BinaryStream) **verified**

Big-endian. `std::string`/`String`: u16 length + bytes (length ≥ 0x8000: `ffff 01ff` + u32).
`ID32`: u32 type, u32 instance. `ID32::Instance`: u32. `bool`: u8.
Containers (vector/map): u32 `(n + 1) * 1009`, then the elements (map: key, value).
Embedded protobuf (e.g. `FidData_c`, `PlayfieldProxy`): u32 length + encoded message.

## Login flow

| Step | Call | Notes |
|---|---|---|
| 1 | → `UniverseAgent::InitiateAuthentication(username, gameID=1)` | **verified** |
| 2 | ← `UniverseInterface::Challenge(data)` | any text; we send 32 random hex digits |
| 3 | → `UniverseAgent::AnswerChallenge(answer)` | `"<client DH public key>-<TEA ciphertext>"` of `user\|challenge\|game id\|password\|`, see "Login encryption" **static** (round trip tested against our own encoder) |
| 4 | ← `UniverseInterface::AckAuthenticate(nAuthStatus, playerID, territoryAddr, cookie, eReason)` | handler `0xb4b580`: `nAuthStatus` 1 = OK; `eReason` (`universe::LoginStatus`) must be 0 (non-zero is shown as a login problem, e.g. 14 `e_AuthFailure`, 13 `e_Banned`, 37 `e_UniverseMaintenanceMode`); **caller instance must equal `playerID.instance`**, cookie non-zero (asserts) **verified** |
| 5 | → `PlayerAgent::Authenticate(account, cookie, territoryVersion=0)` on the territory address | **verified** |
| 6 | ← `PlayerInterface::AuthenticateAck(nStatus=1)` | client proceeds **verified** |
| 7 | → `PlayerAgent::GetStartupData(md5)` | **verified** |
| 8 | ← `UpdateClientPlayerData`, `SetDimensionList`, `PlayerSetupComplete(1)` | see encodings below; the client's GameClient state goes to 7 ("idle") and it drops the territory connection after 30 s of inactivity (timer at `0xb53c9d`) — normal |
| 9 | ← `VerifyClientStillConnected` every 10 s → `ClientReplyKeepCookie` | heartbeat |
| 10 | (UI) launcher shows START; `flow.EnterGame()` = pressing it | `LMO_AUTOPLAY=1` does this from Lua |
| 11 | → `PlayerAgent::CreateCharacterWithData(dim, StrStrMap, u16 region, u16 age, u16 gender, igrID, u32 userType, u32 serviceType)` | sent when the account has no characters; data map empty, igrID `"_"` |
| 12 | ← `PlayerInterface::LoginConnectReady(addr, cookie, ID32 char, PlayfieldProxy)` | decoder `0x7bf400`; we use char type 50000, playfield 1200 |
| 13 | → game server: `ClientToGameserverRPC::Authenticate2(charInstance, cookie, "LMOv1.5@557666_Win32")` | ← `GameserverToClientRPC::AckAuthenticate(1)` |
| 14 | → control frame `01`, `ClientToGameserverRPC::Ping(seq)` (← `Pong`), `GameCharAgent::Ping(seq)` every ~1 s | client FlowControl state `WaitingForFullUpdate` |
| 15 | ← `GameserverToClientRPC::PassBlob` with `PlayfieldFIIR_t` (playfield 51100:1200) | client loads the playfield ("Entering playfield" screen) **verified** |
| 16 | (wait until the account's territory connection has closed — see below) | |
| 17 | ← `UpdateMessage` (create dw::GameObject), `SimpleCharFullUpdateIIR_t`, `FullPlayerCharacterIIR` | character dynel created; FlowControl → WaitingToSendInPlay **verified** |
| 18 | → `ClientToGameserverRPC::SignalPassBlob` with `CharInPlayIIR_t` ← echo `CharInPlayIIR_t` | FlowControl → **InPlay**, world rendered **verified** ([screenshot](img/first-inplay.png)) |
| 19 | → client IIRs: `CharDCMoveIIR_t` (position), `MoveTaskIIR_c`, `QuestCooldownIIR`; GameCharAgent requests (item shop, gear, guild, tutorials) | **next**: appearance (minifigure), stats, movement echo, the GameChar RPCs |

### Login encryption

`answer_challenge` in the Linux build (= Anarchy Online's scheme): the client picks a random
exponent `x`, sends `5^x mod p` (hex) and derives `secret = session^x mod p`, where `p` is the
2048-bit global `prime` and `session` the server public key (global `session`, 512 hex digits;
both strings also in LMO.exe). The first 32 hex digits of `secret` are a TEA key (four
little-endian words). Plaintext = 8 random bytes, u32 BE length, `user|challenge|gameID|password|`
(the last field is an empty string), padded with spaces to whole 8-byte blocks plus one more
block; each block is XORed with the previous ciphertext block (unless its first word is 0) and
TEA-encrypted. Funcom's private key is unknown, so LMOxide servers generate their own pair and
patch the public key into clients (`lmoxide_net::login`). `universe::LoginStatus` names come
from `universe::GetLoginStatusName` (40 values, table at 0x318b520 in the Linux build).

The cookie of step 4 travels to the territory (`Authenticate`), the game server (`Authenticate2`)
and chat (`PASS`); LMOxide makes it random per login and checks it everywhere.


Game server change: `GameserverToClientRPC::RedirectToServer(String "host:port")` (method 2)
makes the client leave its game server ("Client redirecting to …") and send the new one
`Authenticate2` with the same character id and cookie; it doesn't reconnect chat or the territory.
The client takes the new world only while teleporting (a full update while InPlay logs
"SlotPlayerCharacterFullUpdateReceived() called in invalid state 'InPlay'" and leaves the old
playfield drawn), so a teleport to the new playfield goes first. (Used by the retired `!server`.)

Reconnect: after a lost connection the client asks "relocate to a new server?"; Yes calls
`GameClientConnectivity::LoginFromCrash`, which connects once to the remembered territory
address and sends `LoginFromCrash(account, cookie, character)`. A refused connect isn't retried,
so during a server restart the ports are kept listening (tools/keep-listening.py): the connect
waits in the backlog and the restarted server answers it.
## IIRs (state updates)

`GameserverToClientRPC::PassBlob(BinaryStream)` = u32 length + a sequence of IIR records,
processed by `n3Engine::AddNetWorkMessage` (`0x7d4540`). Record (`0x7d6b20`):

```
u32   type id = Java string hash of the registered name     (data/iir_types.json, 117 names)
ID32  identity (the dynel/playfield the IIR is about)
bool  isToBePassedOn
[u32 len + protobuf]  if the class has a header message (GameCodeDynel IIRs: ProtoGameCodeDynelIIR)
...   ReadSubClass (vtable +0x20)
```

The engine calls `PollStatus` (vtable +4): 1 → `Activate` (+8), 2 → queue and retry each frame,
3 → drop (`0x7d56e0`). Builders live in `lmoxide_net::iir`; layouts are documented next to each
builder in `crates/lmoxide-server/src/game.rs`.

Pitfalls found:
- Reading from an empty `BinaryStream` yields an uninitialised value. Every blob/list the
  client reads needs at least its count (`PlayfieldFIIR_t` blob 2 empty → out-of-memory dialog).
- Playfield ID32 type is 51100 (key of the PlayfieldFactory map, `0x96cee0`).
  `PlayfieldProxyData.running_instance` is the key of the client's playfield map.
- Character stats: the HUD (Flash `GetStat`, native `0x821eb0`) reads the dynel's `StatHolder_t`
  (+0xac). `Int32StatIIR` (u32 stat, u32 value; applied by `0x87b270` → StatHolder SetStat) sets
  them; ids are the engine's `stats::e_*` (data/stats.json: Life 1 = max health, Health 27).
  Neither the proto `CharacterStats` nor the full update's two (u32,u32) maps (+0x14c/+0x154) feed it.
- `CoreCharacterFullUpdateIIR` asserts `generic_stats_size == g_Int32StatsOrder.size()` (= 1).

### Dynel creation (solved)

Order: `UpdateMessage` creates a DreamWorld GameObject; then the dynel IIR (`SimpleCharFullUpdateIIR_t`)
whose PollStatus waits for that GameObject creates the dynel through `SimpleCharFactory`.

`UpdateMessage` (`dw::UpdateMessage`, ReadSubClass `0x6ef680`): u8 op (0 = create), ID32,
u32 playfield key, blob. The blob is **little-endian** DreamWorld reflection data (`0x6ef090`):
an object is `u32 byte length` + (`u32 field id`, value)*, field id = ELF/PJW hash of the field
name (`0x4ab4a0`). Struct-typed fields nest the same way; primitive u32 fields are 4 LE bytes.
`dw::GameObject` fields (`0x6f3a10`): `Id` (ID32 = struct {type @0, instance @4}, `0x6f3e80`),
`Position`, `Rotation`, `Scale` (Vector3Member/quaternion structs). Only `Id` is needed.

Territory race: the client drops its territory connection when it moves to the game server, and
FlowControl (`0x410290`) logs out if that disconnect is noticed in any state but 1/3/4/5/7
(7 = WaitingForFullUpdate). The game server therefore waits for the account's territory
connection to close (`sessions.rs`) before sending the world.

### Dynel creation — original notes

Character IIRs (`SimpleCharFullUpdateIIR_t`, type check 50000) derive from
`GameCodeDynelFullUpdateIIR`. Their `PollStatus` (`0x7442f0`) returns 1 only when a
`dw::GameObject` exists for the identity (map at `0x1ef76e0`, value at +0x18); `Activate`
(`0x743fc0`) then creates the dynel through the dynel factory map (`0x1ef7994`; `SimpleCharFactory`
is registered for 50000 in `0xde1b80`), and `n3DynelFactory` (`0x7d3110`) asserts the GameObject
exists. So something must create the GameObject first — not yet found. Candidates creating
GameObjects: `0x6e4960`/`0x6e4f80`/`0x6e5520`/`0x6e5ae0` (DreamWorld playfield modules, called
from `0x9e0860`…), `0xdf2d80` (game code), `0x6ea4c0`/`0x6fce20` (via `0x6fab80`). The playfield
IIR's blob 1 (nested objects created through the map at `0x1ef7a08`) is another candidate.

### Characters in the world

- **Stats** (HUD health bar etc.) live in the dynel's `StatHolder_t`; `Int32StatIIR` (u32 stat,
  u32 value) sets them. Ids: data/stats.json (Life 1 = max health, Health 27, Level 54,
  MonsterData 359, GmLevel 215).
- **Body and costume** come from `CharacterStats.monster_data` (plus `monster_scale` 100):
  each minifigure item template has a SetStatGameAction MonsterData → its own monsterdata
  (Astronaut 663929 → 663910; table in game.rs). 2212 in the templates' stat block is only the
  generic body ("Aztec_Warrior"). Without monster_data remote characters are invisible.
- **Other characters** need `UpdateMessage` (GameObject) + `SimpleCharFullUpdateIIR_t` + stats +
  `CharInPlayIIR_t`. Despawn: `UpdateMessage` op 1 (u8 1, ID32).
- **Movement relay**: the client sends `MoveTaskIIR_c` for click-to-move (u8 task type 0, start
  pos, u8 0x0f, 10 zero bytes, f32, u32 n, n waypoints, 16 zero bytes) and `CharDCMoveIIR_t`
  for keyboard movement (u8 flags, pos, ...). Relaying MoveTaskIIR_c with the mover's identity
  makes remote characters walk. Move tasks are read by a factory (u8 type → creator table:
  0 Wait, 1 Path, 2 Rotate, 3 Jump, 4 List, 5 Ballistic, 6 Animated, 7 Formation, 8 Track (turn
  to face a dynel), 9 Link, 10 SetPos, 11 GroundAlign, 14 ActiveDodge, 15 Attack) and validated
  (`IsValid`). `MoveTaskIIR_c::Activate` first calls `Vehicle_t::SetSyncPos(start)`: within 3 m
  of where the client shows the character it is eased there over 0.3 s, further away it jumps
  (`PlaceAt`). Paths run at the character's speed stat 1397 (path flags 0).
- **Keyboard movement** (`CharDCMoveIIR_t`, PlayerMoveUpdateData): u8 flags (0x10 yaw-only
  rotation, 0x04 no velocity, 0x08 no second vector block), pos, rotation, u8 alignment mode,
  [velocity], [vector, u8], f32 rotation speed, u8, u8. While moving the client sends one every
  ~0.2 s with the velocity (flags 0x18), and one without (0x1c) when it stops (thresholds in
  `Vehicle_t::UpdateServer`: stop 0.1 s, deviation 0.2 s, tick 1.5 s). The original server
  echoed it unchanged. On another client it moves the character only in direct-control mode
  (`Vehicle_t::UpdateControlMode`: a player character's vehicle without a move task), placing
  it (SetSyncPos) and keeping it moving at the velocity until the next update.
- **Movement animations** (walk and run): every look's EMotion FX anim graph (e.g. 208706)
  plays them from three parameters: `velocity` (the vehicle's speed / scale, set each frame by
  `n3VisualDynel::Run`), `basewalkspeed` and `baserunspeed` (graph default 5.6, the players'
  speed). `CoreCharacterFullUpdateIIR::Transfer` sets the float stats 1396–1402 from
  CharacterStats `movement_*_speed` (fields 40–46, 0 when absent), sets MonsterData (which
  builds the look), then gives the anim component `SetWalkSpeed(stat 1396)` and
  `SetRunSpeed(stat 1397)`. `EmotionFXCharacter` caches -1 for both, so a 0 is written to the
  graph: walk and run don't play and the character slides in its idle pose, while attacks
  (other parameters) still play. The record's own float stat list doesn't help: it is applied
  after the core part (`SimpleCharFullUpdateIIR_t::Transfer`). Live sent the speeds in
  CharacterStats for every character (1460 in the capture); the server does too (`game.rs`
  `movement_stats`). Until then, every character built from spawn records slid. A look change
  (`SimpleChar_t::SetStat` 359 -> `SetAnimatedMesh`, which ignores an unchanged mesh) builds a
  new graph that keeps its 5.6 defaults, which is why flipping a player's look to the generic
  body (2212) and back 1.5 s after entering a playfield (`refresh_costumes`) made players
  animate, and why enemies (never flipped) kept sliding.
- **BCC tree of characters**: live's CharacterStats also carried `bcc` 12488 (stat 21, the
  CharacterBcc tree: `SimpleChar_t::SetStat` -> `BehaviorControlCenter::SetID`) and
  `bcc_state` (stat 20, mostly 1). The server sends neither: the client's default tree is the
  same 12488, but the state node stays empty until a state change (setting 1, the default, does
  nothing). Walking doesn't need it (the anim graph above); `UpdateMovementAnimation` only uses
  it to abort the local player's commands on movement.
- **NPC movement** (recorded session): `MoveTaskIIR_c` with a ListMoveTask of PathMoveTasks
  along navmesh waypoints, sent when the NPC's plan changes (a path in progress was re-sent
  with its current start); `StopIIR_c` (pos, rotation, u8 jump, u8 wait) when it stops;
  TrackMoveTask (8) to face the player it fights. NPCs' speed stats 1396–1402 came with their
  SimpleCharFullUpdate (float stats): the values of one client movement set (RDB 1010205:
  basewalkspeed, baserunspeed, basesprintspeed, basereversewalkspeed, chargespeed; turn speeds
  1401/1402 always 50) per NPC template, the same on every record of a template in the live
  capture (content npcs `movement`).
- **Keyboard movement** needs stat CharRadius (421): the collision capsule radius is
  CharRadius × MonsterScale / 10000, and with 0 `Vehicle_t::CollideAndSlide` blocks every step.
  CommandQueueSize (1360) defaults to 1, which makes the queue "full".
- **Chat** (chat.rs): stock 1.5 shows the chat window to GMs only (Modules.xml ChatGUI criteria
  `stat:gmlevel!=0`) and emptied `ChatServerInterface_c::DoTell` (no "/tell"); both were late
  changes before shutdown. The patch server and patches/patch-client.py remove the condition and
  make DoTell call the virtual `SendTell` (Linux build only). They also load the BagOpenEvent
  module at GUI start (see "Congratulations! You got a new minifigure." below).
  The chat server is plain IRC (CRLF lines, zlib unless LocalConfig `ChatCompression=false`) at
  the address from `PlayerInterface::ChatServerConnectReady(String "host:port", u32 cookie,
  ID32)`, sent before LoginConnectReady. Client: `PASS :<cookie>`, `NICK <name>-<PlayerID>`,
  `USER ...`; server: `001`, and `JOIN #ChatGroup_General_D1_1` (the window's default "Global"
  tab needs a joined `#<group>_D<dim>_<n>` channel). Before sending, the client asks a
  hard-coded filter URL (`http://chatfilter.funcom.com/rest/chat_filter?...`; patched to our
  `/rest/chat_filter` by patches/patch-client.py) and sends only if it answers
  `{"result":"0","filtered":"..."}`. Channel lines then arrive as `FILTEREDPRIVMSG <target>
  [<hash>] :<text>` and are relayed as `PRIVMSG`; "Say" goes to the game server
  (`GameCharAgent::VicinityChatMessage`) and is shown to others via IRC `VICINITYCHAT`.
  The client drops `VICINITYCHAT` from a sender that isn't a nearby dynel, so server lines go
  out as `:Server!u@<inst>.0.0 PRIVMSG #ChatGroup_General_D1_1 :…` (broadcasts, shown
  "[General] [Server]") or as a tell `PRIVMSG <own nick>` (command answers, purple "[Server]").
  Tells: the client sends `FILTEREDPRIVMSG <name> …` (no `#`); the receiver must get
  `PRIVMSG <its NICK>`, else the line has no group and is dropped. Team chat: a joined channel
  starting `#ChatGroup_Team` (`ChatServerInterface_c::SlotChannelJoined`; the window's Team
  button matches `ChatGroup_Team`); the server JOINs/PARTs `#ChatGroup_Team_D1_<team>`.
- **Client file patches** survive the patcher because the HTTP server rebuilds FileList.bin
  (RootHash) and PatchVersion from the local files (see http.rs `rebuild_file_list`).

## Friends and teams (community.rs)

The community server's RPCs travel on the game connection (`CSPlayerAgent` →, `CSPlayerInterface`
←, endpoint instance = character). Addresses are the Linux build's. Character ID32 type 50000,
team 57001 (raid 57016).

- `GroupElement_c` = u32 length + `GroupElementData` (proto). The client uses
  character_instance, name, dimension, playfield and member_slot_index (0..3: list / map marker
  colour). `TeamInfo_c` (0x197c236) = ID32 team, ID32 leader, vector<GroupElement_c>, u32 loot
  mode, u8 need/greed, u8, ID32 master looter, u32 loot threshold. `Friends` = u32 length +
  `FriendsData`. `RemoteFormat` = one String.
- **Friend codes** (Social window): `GameCharAgentProject` 27 RequestMyFriendKey →
  `GameCharInterfaceProject` 0x13 RequestMyFriendKeyReply(String "XXX-XXX-XXX-XXX") (recorded
  live); 28 RequestAddFriendWithKey(String) → 0x14 RequestAddFriendWithKeyReply(u32: the
  friend's character instance, 0 = not found), after which the client sends CSPA 105
  SignalAddFriendByID. Our codes encode the instance (community.rs `friend_code`).
- **Friends list**: the client never asks; 0xc3 SignalFriendsListUpdate is an upsert per friend
  (online status, playfield proxy); 0xc4 SignalFriendsRemoved (entries with only the instance).
  0xbe FriendInviteFrom(GroupElement) → Yes/No → CSPA 102/103. Remove: CSPA 108.
- **Teams**: CSPA 3 TeamInvite(ID32, string, bool) → invitee 0x01 TeamInvite(GroupElement,
  string) (Yes/No dialog), inviter 0x0c YouInvitedToTeam; CSPA 8/9 Accept/DeclineTeamInvite(ID32
  inviter). **0x10 YouJoinedTeam(TeamInfo with every member, bool feedback)** is what puts a
  client in a team; others get 0x16 TeamJoin(team, GroupElement, bool). Leave and kick are
  `GameCharAgent` 9 LeaveTeam() / 10 KickFromTeam(ID32) → 0x15 TeamLeave(team, GroupElement,
  bool) to everyone (0x25 YouGotKickedFromTeam only shows text), 0x18 TeamDisband(team) when one
  member remains (the client also leaves by itself then). Leader: CSPA 14 → 0x19
  SetNewTeamLeader(team, GroupElement, bool). 0xbd TeamMemberLinkDeadUpdate(ID32, bool **online**).
  Live sent 0x02 YouAreNotInTeam at every playfield entry.
- On the game server: `AddToGroupIIR_c` (ID32 group, ID32 leader) / `RemoveFromGroupIIR_c`
  (ID32 group) on a character, or ProtoCoreCharacterIIR team_id / team_leader_id in its full
  update, set the team the client compares in `SimpleChar_t::SameTeamAsClient`. Map markers:
  GCA 125 RequestTeamMemberPosList(vector<u32>) → GameCharInterface 0x7c
  UpdateTeamMemberPosList(vector<{u32 instance, i32 x, y, z}>).

## Message boxes

- `GameCharInterface` 0x58 **ScryShowMessageBox**(String text, int text1, int text2, int text3,
  int tip1, int tip2, int tip3, int ctx, String custom name, uint64 cookie) opens a
  "Notification" dialog (ASDialogBox) with the text; text1 = text2 = -1 gives No and Yes buttons
  (ScryMessageBox::Init). The client answers `GameCharAgent` 50 **ScryMessageBoxAnswer**(int
  answer, int ctx, uint64 cookie): 1 Yes, 2 No or closed (a box closed by a teleport answers 2
  too). 0x59 ScryCloseMessageBox(uint64 cookie) closes it. Used for portals whose teleport window
  is empty (73, 74; teleport.rs). Verified with the Linux client.

## Portal doors

Live sent a door at every portal (LMO_Captures.cap, e.g. the hub's 8): UpdateMessage +
`DoorFullUpdateIIR_c` (type 51016): ProtoGameCodeDynelIIR, ProtoSimpleDynelIIR (kdtree 0, name
`empty_monsterdata_1x1x1`, display name `<localized id=guid category=55000>`, cars_group 1,
field 7 = 51016, is_closed 1), u32 visual, u32 resource type (1010201), u32 0, six f32 max (empty
box), f32 scale, 13 zero bytes. No CARS stat record followed. Clicking it (or E) sends LookAtIIR_t
and ObjectInteraction (CommandType 18, data = door ID32 + action 6, then 0x22 stop use); live
answered with ScryShowTeleportMessageBox (the jail's "To Freedom" door with a Yes/No
ScryShowMessageBox). LMOxide spawns the client data's door spawns within 5 m of a portal
(teleport.rs, world_data.rs `portal_door`); a used door's window stays open until the player is
8 m clear of the portals. Click and E verified in the Linux client (2026-10-28).

## Loot (loot.rs)

- Only the bag's **owner** sees its items (`ProjectLootBag::OnEnteringPlayfield`), so team loot
  is one bag per member. After each bag live sent `NewAllowedLooterIIR_c` (ID32). CanLoot
  (0x122bb2a): allowed looter 0 = anyone, a team id = its members, a character = that one.
- **Minifigure parts** (RDB 1000645 id 1 `MinifigurePartsData`, data/minifig_parts.json): three
  per minifigure, owned as **tokens** (UpdateTokenAmount gained/spent; token 1SSNN head, 2SSNN
  torso, 3SSNN legs). The part item (dynel type 34002) is clicked, not auto-looted.
- **Room check**: ClientLootBag::CanLoot refuses an item ("InventoryFull", no TryLootItem) when
  the inventory it would go to (`ItemHolder::GetItemTypeInventory`) has no free slot: 34001 bags
  -> 110002, static-template items (stars) -> none, everything else incl. parts -> backpack 104
  (`ItemHolder+0x50`, created empty by CoreItemHolder::Initialize). Live's FullPlayerCharacterIIR
  carried 101 (32), 104 (50), 112 (48), 113 (48), 120 (20), 119 (24), 110001 (160), 110002 (200).
- **Clicking and E** (`Combat_MainAttack`, key E in Hotkeys.xml; `Target_InteractBuild` is
  gamepad only) end in the same `ActionModeDefault_c::UseTarget(target,
  SimpleChar_t::GetDefaultCharacterAction(target))`: E takes the auto-aim target, a left click
  the object under the cursor (`MouseSelection_c::TraceObjects`: loot first, then characters,
  simple dynels and destructibles; `CanSelect` refuses CarsGroup 5 unless GM). Quest-goal CARS
  rules (RDB 1010505, merged copy; group type 3/13/33 HasQuestWithHash: value = goal hash, value2
  = goal id) refuse actions on one template while the journal has the goal: the jail's cracked
  wall 198247 everything during 228 "Talk to Swashbuckler" (9AQ4, rule 446247), the tutorial's
  Crystal Compass 611816 everything during 330 "Follow the Video Game Guy" (YMQL, 611819), the
  Grotto Throne 238278 use and friendly actions during 125 (PM25, 238282); 440470 (the wall
  during 220) isn't in the merged copy, so the client never loads it. The client applies them
  itself; the server refuses hits as well (content objects `refused`, npc.rs `hit`). Action 6 (use:
  simple dynels and destructibles passing the CARS USE rule, CarsGroup 1/2/4) enters
  ActionModeClickToUse (walk up, `DoUse`); 0xc (talk); 0x12/0x15 attack. A loot item
  (ClientLootBag 51340) gives 0x13 only when its parent bag (51322) **can be opened**:
  `SimpleDynel::CanOpen` = CARS USE (for loot bags: the looter check, CarsGroup ignored) and
  `CanBeOpened` (+0x33a, CoreLootBag ctor) **and IsClosed**. Live's bags were sent closed
  (ProtoSimpleDynelIIR name "XX_Loot Bag", template 1209, cars_group 0, is_closed 1,
  interaction_radius 50); ours lacked is_closed, so a click on a part did nothing (fixed
  2026-10-26; the click itself is not verified in game: injected clicks don't reach an
  unfocused client's world input).
  `GameCharAgentProject` 0x15 ConvertMinifigureParts() → 0x22 response (1 = done); 0x16
  BuildminifigureFromParts(u32 template) → 0x23 response (0 = built).
- **Minifigure bags** (dynel type 34001, one per minifigure, data/loot_items.json; inventory
  110002, sent in FullPlayerCharacterIIR, max 200): on pickup `GameCharInterface` 0x24
  AddItem(ID32 (110002, char), i32 pos -1, entry, u8 0) starts the reveal (pos -1 isn't stored);
  then AddItem into 110001 for a new minifigure, or stars for a duplicate.
- **"Congratulations! You got a new minifigure."** (BagOpenEvent.swf, Modules.xml module
  BagOpenEvent, criteria `bag_open_event`): the SWF opens itself. Its controller listens to the
  collection (110001) inventory's SignalItemAdded (`InventoryGame_c::SetItemEntry` → InventoryIF
  +0x28 → `asc::Inventory::SlotItemAdded`) and the bag inventory's SignalItemSpawned (AddItem at
  -1: remembers the bag's minifigure; a following token-100 change shows the duplicate text), then
  sets `bag_open_event` itself. So an AddItem into 110001 is all the server sends (story
  minifigures too, `grant_story_minifigure`). Two client conditions (seen in the Linux client
  2026-10-29): (1) the module must be loaded: stock `GMF_PRELOAD_AT_ENTER_GAME` is loaded only by
  `ModuleController_c::ProcessAtLoginPreloads`, called only from the login screen's Login
  (`asc::ASAccountManagement::LoginAccount`), not for `-username/-password` starts, so the
  patch server and patches/patch-client.py make it `GMF_PRELOAD`; (2) the SWF looks the
  minifigure up with `ASMinifigureList::GetMinifigureItem(template)`, which fails ("Trying to a
  minifigure without data associated") until something called `MinifigureList.GetList()` in that
  session, which only the Collection window does: the window shows once the player has opened
  the Collection since logging in (live had the same rule; it isn't the server's to change).
- **Chests** are items in a bag with stat LootType 1 (free) / 2 (member): the client shows the
  chest model at the bag + Loot_Offset; clicking sends TryLootItem; the server drops the chest's
  contents as a new bag. The LootTable contents were server-side.

## Spell action lists and channels (actions.rs)

A spell record (RDB 1000621) is u32 5, u32 0xc76b, u32 number of lists, then per list u32 event
(`GameData::GameActionList_e`), u32, u32 count and the GameActionData entries (see
`tools/re/gameactions.py`). Events: 0 OnUse, 1 OnRechargeDelay, 33 OnChanneling (every channel
tick), 35 channel start, 36 OnChannelingEnd, 39 PreUse (names from Funcom's "DEV TECH Channeling
… Echo" test nanos). Action criteria (u32, u32, kind): 91 = the caster has upgrade ability b,
166 = buff a's counter equals b, 19 = always (an operator).

The client runs the client-side actions (non-null GameActionFactory instantiator) of its own
spells: `MagicCommand_c::DoSystemsImpact` casts the use list and `MagicCommand_c::OnRun` the tick
list (0x21) every ChannelingInterval, ChannelingTicks times (it logs "Channeling tick, %d left").
Server-only actions (CastNano, area/column formulas, WeaponHit, AddBuffCounter, ColumnDash,
ground effects) are the server's. A channel ends with BCC action 20 (`FinishChannel`): sent by
the client when the button is released (`ActionModeDefault_c::CancelSpellOnRelease`), or by the
server to the client (`MagicHolder::FinishChanneling`). While channelling, the client reports
where it aims: `GameCharAgentProject::UpdateSpellTargetPosition(u32 command, Vector3)`.

Combos and mode switches **verified**: the client casts whatever spell a shortcut shows, so the
next combo step comes from the server. A step's PreUse casts a combo buff (e.g. 317746 "switch
combo 1 to 2") whose only action is the server-only type 53279 (missing from the client's
registry), {TemplateID, TemplateID2}: the original server sent
`GameCharInterface::OverrideShortcut(int 2, int position, u32 old, u32 new, int switch time cs)`
when the buff went on (recorded: 2, 104, 317739, 317740/317741, 100; 104/105 = the normal and
special attack shortcuts) and `ClearOverridingShortcut(int position)` when it was removed (the
next step's RemoveBuff) or ran out. Buffs of Jekyll, Red Hood, Hun Warrior, Spooky Girl, Jester,
Classic King and Battle Mech use it too. The overriding spells must be learned.

## Levels, XP and minifigure ranks (progression.rs)

- Player: stats XP 52, Level 54, LastXP 57, NextXP 350 (the XP bar, XpBar.swf: progress =
  (XP − LastXP) / (NextXP − LastXP), "+N XP" from the XP stat's change). Recorded level 1: XP 0,
  LastXP 0, NextXP 200; per kill `StatIIR_t` XP. The client computes Life = Level ×
  HealthPerLevel + the minifigure's health.
- Level-up (the server's level scripts 556-585 and 1015, one per level; not recorded): Level, the
  health stats and full Health; `EffectPackageIIR` 162167 on the player (the level toast:
  particle_generic_levelup, sound_fxpackage_GUI_levelup, a camera shake; sent to everyone on the
  playfield); `AddTag` of the level's tutorial tag (level 2: 393 LevelUp, whose talking head says
  "You made it to Level 2"; 6: 642 Level6Pusher; 3, 8, 10, 13, 15: 720, 721, 445, 798, 796, not
  in the lore tree). Spell 423600 (script 990) is done on the server: the heal, knockaway 423601.
- Area level cap: the 5th of the 6 u32 after `PlayfieldFIIR_t`'s blobs (stored at +0xe8;
  `SimpleChar_t::GetMaxLevelCap` = min(it, TWK_MaxPlayerLevel), 0 = none). Recorded 11 in
  Pirate World, 0 in the tutorial. At the cap the XP bar shows "You have reached the maximum
  level for this area".
- Minifigure items: MinifigureLevel 3000058 (rank 0..8, fresh minifigures 0), MinifigureXP
  3000057, MinifigureActiveUpgrades 3000098, MinifigurePurchasedUpgrades 3000106, MinifigureHealth
  3000092, InventoryItemGeneric1/2 3000112/3000113 (achievement counters). Rank-up:
  `GameCharAgentProject::LevelUpMinifigure(uint32 template)` (0x12); the GUI allows it when the
  player level reaches lore tag 466 + rank's Level stat and the rank is below 8
  (CarouselView.CanUpgrade). The server answers with SetItemStat for the item and
  `SignalMinifigureUpgradeResponse(uint32 template, int32 result)` (0 = done).

## Achievements (achievements.rs)

Achievements are tags of the client's lore tree (RDB 1000108, protobuf `LoreTreeBuf`: node 1
Lore, 2 Achievements, 3 Titles; data/achievements.json from `tools/re/extract_achievements.py`).
Node stats: AchievementPoints, AchievementRewardValue with RewardIcon (530321 = stars),
MinifigureTemplateID, TagCounterStat + TagCounterValue (progress counters). The server grants
one with `GameCharInterface::AddTag(uint32 tag, uint32 timestamp)` (0x1a; live sent timestamp 0)
and the client shows the "achievement" pop-up (GetEffectsController.swf, for visible
achievements and sub-achievements). Every `FullPlayerCharacterIIR` (login and each teleport)
carries the earned tags in its header protobuf: `ProtoFullCharacterIIR.character_tag` (field 1,
packed; recorded after the tutorial: 385, 394, 395, 4121, 4221). The client builds its tag list
anew from it: without them every achievement showed as locked (Total Score 0) after a teleport.
Live sent no AddTag for the old tags on playfield changes, only for new ones.

The Achievements window reads progress counters from the player's stat (TagCounterStat) or, for
a minifigure's achievement, from that minifigure item's stat in the team (101) or collection
(110001) inventory, so every copy of the item (the collection refresh at CharInPlay, team
refreshes, AddItem) carries its counters.

Recorded per enemy kill: `SetItemStat(ID32 (101, character), team position, 3000112, n)` (the
active minifigure's InventoryItemGeneric1), `StatIIR_t` 3000116 (TaCoPlayerNPCKills) on the
player, then AddTag for what was completed (e.g. tutorial tag 385 "XPBar" after the first
kill). Each minifigure's achievements say what its two item counters count ("Smash 1000
Monsters", "Build 100 Buildies", "Smash 50 Witches"); player counters: 3000116 kills, 3000126
smashables smashed, 3000119-3000123 collectibles, 3000140-3000142 seasonal.

## Item Shop: minifigure upgrades (shop.rs)

The Collection's upgrade popup (CollectionGUI UpgradeAbilityInfo.as) prices an upgrade with
`ItemShopInterface.GetItemWithHash(m_ShopItemID)`. Every upgrade's shop item id is unset in RDB
1000643; RDBMinifigureUpgradeData::ReadData (Linux 0x178a9f6) defaults it to
"MinifigureUpgrade<position + 1>", so twelve items serve every minifigure. Without them the
price is blank and the button dead (live sent only ItemShopCurrencies in the recording).

- `UpdateItemShopItems` (GameCharInterfaceProject 0x17): i32 methodId 3, vector<ItemShopItem>.
  An item (operator>>(BinaryStream&, ItemShopItem&), 0x1807281): u32 shop id, u32 template, str
  hash, u32 item effect (6 = a "purchase world" link), str name, short description, long
  description, additional info (a numeric string is an LDB id, category 100), u32 icon, u32
  large icon, u32, u32 use requirement, u32, vector<ItemCost {u32 currency, f32 price, f32
  discount, u32 stack size}> (AS3 ItemShopCost: price and discount are Numbers; a u32 price
  shows as 7e-44), vector<str> groups, vector<u32> effects, str url, str, str, u32, u32
  required flags (against stat 511), u32 flags (bit 1 sale, 2 hot, 3 pending).
- The client asks with `RequestItemShopTransaction(1, 0, 0, 0, 0)` at login; a purchase is
  `RequestItemShopTransaction(3, target template, shop id, currency, amount)` (stars = 2).
  Answer `ItemShopReply(7, template, 0)` or `ItemShopReplyError(6, template, message)`; until
  one arrives the client blocks further purchases. The open upgrade panel refreshes on
  `SignalMinifigureUpgradeResponse(template, 0)`.
- The bought upgrade: item stats PurchasedUpgrades (3000106, a bit per position),
  ActiveUpgrades (3000098), MinifigureLevel (3000058), MinifigureXP. The live capture (2016,
  team inventory 101) had MinifigureLevel = the number of *active* upgrades, not bought ones
  (the server still sends its rank; they agree while one upgrade per tier is active).
- The panel: tiers at positions 0, 1-2, 3, 4-5, 6, 7-8, 9, 10-11; tier t opens at the player
  level of lore tag 466 + t (3, 6, ... 24) once an upgrade of the tier before is active.
  `LevelUpMinifigure` exists, but the UI never sends it.

## Characters per account

An account's first character has the account's id; further ones get their own (above 16M,
clear of account ids). UpdateClientPlayerData's character map lists them (PlayerCharacterData_t
u32 account, u32 character); the launcher's character screen offers the others' slots as
"Create new Hero" (`CreateCharacterWithData`, then the creation flow below), `LoginCharacter`
names the character picked. Its delete (X, then typing DELETE) sends PlayerAgent
`RequestDeleteCharacter(instance)`; there is no "deleted" reply, the server sends
UpdateClientPlayerData again. Deleted characters are written to
`<data dir>/deleted-characters/<id>-<time>.json` first (not deleted if that fails; never while
in play). The game server accepts a character whose account owns the login
cookie; the chat server maps the cookie's account to the character it plays.

## Buildies (buildie.rs)

Buildies are `DestructibleFullUpdateIIR_c` dynels of type 51321 with CARS group 1 (the pirate
tutorial's ramp, wind propeller, mortar and cannons; recs 6909-29358 of the recorded session).
Building, as live did it:

1. Client: `LookAtIIR_t` at the buildie + `BehaviorControlCenterIIR_c` action 3, CommandType 18,
   CommandMessage {1: 686, 2: client id, 5: 10, 6: 0, 10: player ID32}, data = buildie ID32 + u32 0.
   Server: echoes the LookAt and answers action 4 (success, field 3 = server command id).
2. On the buildie: `FloatStatIIR` 3000073 (BuildableTickAmount) = summed build rate per tick (player 62.0, a
   scripted NPC 19.0, both 81.0); `ScryScriptIIR_c` "buildableStart"; `StatIIR_t` 3000071 (BuildableIsBuilding) = 1.
3. Every tick `StatIIR_t` 27 (progress) += rate, capped at the maximum (1600; one cannon 1100).
4. Done: stat 27 = max (sent twice), stat 455 = 58, `SimpleDynelVisualChangeIIR_c` (4, built
   mesh), ScryScript "buildableStop", VisualChange (2, 0), stat 1050 (CARS group) = 5 (twice),
   FloatStat 3000073 = 0, stat 1050 = 5. A bouncer (a buildie over a jump pad) is then hidden
   (`UpdateSimpleDynelIIR_c` 00000000 01010001) and its `Jumper` simple dynel, hidden until then,
   shown (00000000 00010001) with CARS group 3; the ramp keeps its built visual.
   The builder's animation: right after the interaction's success the client queues CommandType 1
   (data u32 104); live answered success and set the player's stat 20 (BCCState) = 104, back to 1
   when the build ended.
5. Commands the client queues while a build runs get action 4 then 5 (failure, reason 21).
   After a stop (player left), restarting reset 3000071 and stat 27 to 0 first.

The tick interval isn't recoverable (the recording keeps only the microsecond part of times).
A full update of a built buildie (sent to newcomers) has SimpleDynel field 1 = the built visual,
CARS group 5, no particles, Health = max and the Destructible's 4th field = 1. The jump pad
under a buildie (a separate `Jumper` dynel) is in CARS group 5 until it is built, then 3.

## Levers, gates, pressure plates (scenery.rs: shown, not functional)

- They are playfield simple dynels (RDB 1000057): `lego_lever_a_interactable` (Space Colony 3200 ×5,
  Gauntlet 6300 ×2), `module_wall_4x4_gate_lego_myth_interactable` (6300, Medusa's Lair 2300, 4610),
  `pressureplate_red/yellow/green` (Ruined Fort 5300, 9 each), Medusa mirrors (2310, 6300), grates,
  portcullis, collapsing floor. Live sent nearly every 1000057 entry as a server dynel (recorded
  playfields: 19 of 21 in 1300, 10 of 10 in 4600), with its own sequential instances; we only
  send the jump pads, so these are missing in game.
- No lever, gate or plate is used in the recorded session, and no client data links levers to
  gates or describes the plate puzzles (Gauntlet has quest areas "Quest_PressurePlateRoom",
  "…Complete", mirror/maze/dodge/buzz/shooting/tiki rooms in RDB 1000055): that was server script.
- Client side: a usable SimpleDynel (CanUse: CARS check, not CanBeOpened) sends a
  `UseDynelCommand` (StopUse queues one with 0x22). Levers and gates have EMotionFX motion sets
  (1050004 520506 / 475033): `open`, `close`, `anim_0` (closed state), `anim_1` (open state).
  `UpdateSimpleDynelIIR_c` mode 0 = u8 hidden, closed, can-be-opened, usable (+0x338..0x33b,
  no animation); mode 1 = ID32. `SimpleDynelVisualChangeIIR_c` states: 0/1 particle effect
  (looping/one shot), 2 stop particle, 3 visual data, 4 collision (KD-tree) id, 7 fade in,
  8 fade out (u32), 9/10/11 visual data variants. `ScryScriptIIR_c` 0-2 start client script
  groups, 3/4 delete them.
- Tried with the Medusa mirrors (mirrors.rs, 2026-10-25): using a usable simple dynel sends an
  ObjectInteraction command (CommandType 18) whose data is the dynel's ID32 and u32 6, then
  another with u32 0x22 (StopUse); the command's own target is the player. Changing `is_closed`
  (mode 0, with or without can-be-opened) plays no motion and doesn't change the pose, nor does
  spawning with the other `is_closed`; a repeated `SimpleDynelFullUpdateIIR_c` doesn't take a new
  rotation; a despawn followed at once by a spawn of the same id leaves nothing (the fade-out
  deletes the new one): a 1.5 s pause between them works. A projectile fired by a simple dynel
  or a particle in its VisualData showed nothing. The mirrors' "+"/"-" marker pairs give the
  puzzle (tools/re/extract_mirror_puzzles.py).
- Solved later: interactable looks (mirrors, levers, gates) have blend setup 474600, a state
  machine on the parameter `anim`; `EffectPackageIIR` 474576 (an `emotionfxattribute` effect)
  sets it 1 (plays `open`, rests in `anim_1`), 474575 sets it 0 (`close`, `anim_0`). Particles
  on a simple dynel: `SimpleDynelVisualChangeIIR_c` state 0 (looping) / 1 (once): u32 particle,
  i32 attractor (must be > 0; live sent 35), f32 yaw (degrees), f32 x, y, z offset (cm); state
  2 + u32 n stops the n-th. Particles in a full update's VisualData get attractor 0 and don't
  show. `reflect_projectile` only sets stat 1389 (projectiles hitting it go back to the caster:
  Medusa's boss fight).

## Missing game data

The archive lacks the RDB packs (playfield data type 1000049, many 1000141, …). Funcom's patch
server `http://update.lego.funcom.com/legoupm` still serves them (2026-10); `--upstream` makes the
HTTP service fetch and cache them (`rdb-cache/`), unwrapping `IOz1` = "IOz1" + u32 LE size + zlib.
The client stores fetched resources in its own `RDB/` folder.

### Encodings

- `ClientPlayerData_t` (`0x7c0000`): u32 (unknown, we send the account), map<u32, character>,
  map<u32, u32>. Character entry (`0xb49e80`): u32, u32, str, str, str, u32, u32, str,
  5×u32, 64-bit (`0x60bcb0`), u32, u32, str, u32, u32, str, u32, u32 — field meanings not yet
  mapped (UI properties include m_Index, m_ActiveTemplateID, m_FactionId, m_CreateCharacter,
  m_Level, m_CollectedMinifigures; `ASCharacterData`).
- `DimensionData` (`0x12ea940`): 8×u32, bool, u32, bool (UI: m_Id, m_Name, m_Language, m_Load,
  m_Rules).

## Client logging

`dbDebug.conf` in the client folder: `DebugLevel=N` logs messages of level ≥ N (lower = more;
the shipped value is 3). `DebugLevel=1` with `TypeMode=select` logs every RPC dispatch
("Dispatcher_t ... calling 'X'"), FlowControl state changes and GameClient states (very large
logs). Parser: `0x4818a0`.

## Client god camera (free camera)

The release client keeps Funcom's debug free camera ("Godcam"); it needs bit 4 of the GmLevel stat.
- Hotkey `Debug_ToggleCameramode`, Ctrl+Alt+V (`Data/Gui/Default/Hotkeys.xml`, group "GM/Debug").
  `CoreHotkeyDispatcher::DebugToggleCameraModeMessage` (0x112c6c4, Linux build) toggles
  `CoreGameCamera::ActivateGodCamera` (camera mode 11, `GodCameraMode`) /
  `ActivatePreviousCameraMode`. `ActionModeDefault_c::UpdateGodCamera` feeds it the mouse
  (right button held: look around, `GodMouseCameraControl`); the wheel zooms.
- Enable it: give the account a GM level with bit 4 set (`lmoxide-server --data-dir <data> account
  gm <user> 6`: 6 = 2|4, still admin for the server), then log in again. Verified 2026-10-27 on
  Hyprland with the native client: Ctrl+Alt+V works by hand and when sent with `hyprctl dispatch
  send_key_state` (Control_L down, Alt_L down with mods "CTRL", v with mods "CTRL ALT").
- Keys in god cam (`GodCameraMode::SlotKeyboardKeyDown`, HID codes mapped to letters; full list for
  players in [GOD-CAMERA.md](GOD-CAMERA.md)): X freeze (byte +0x198, the legend's "freeze camera"),
  R back to the player, F places the player's character at the camera (`Vehicle_t::PlaceAt`, client
  side), Z forced height, PageUp/PageDown speed, 0-9 jump to bookmarks, Ctrl+0-9 set one (in
  memory only). Its keys are cleared while a GUI input node is active.
- Alt+F9 (`Debug_PosToClipboard`, `CoreHotkeyDispatcher::DebugPosToClipboardMessage`) in god cam
  copies `/luac camera.god{pos={x, y, z}, rot={x, y, z, w}, fov=f}`; outside it, the plain position.
  `/luac` (chat command, mask 2) runs Lua; `camera.god{...}` (`Lua::LuaCameraGod`) sets the FOV,
  calls `ActivateGodCamera` and `SetPositionRotation`. The dev UI's Camera spots keep these lines.
- The server never learns the camera's position (no message carries it). Integration options:
  F (character to the camera) then the server sees the move; the server can drive the camera with
  ScryScript camera commands (`SetCameraTargetScriptCommand_c`, `CameraPathScriptCommand_c`,
  `CameraTrackScriptCommand_c`, `UseNormalCameraScriptCommand_c`), not yet decoded.

## Client hotkey GM gates

The `gmlevel` attribute of a `HotKeyGroup` in `Hotkeys.xml` is only stored, and editing the file
can't unlock a hotkey: the gates are compiled in. `CoreHotkeyDispatcher::CoreHotkeyDispatcher`
(0x115e320) connects each hotkey id to its handler and stores a bitmask for some of them;
`HotkeyManager_c::TriggerHotkey` (0x1e76b48) evaluates `stat:gmlevel & <mask>` (format string at
0x2fd6bb0) and drops the key when it's 0. GmLevel is stat 215, sent by the server from the
account's `gm_level` (`int32_stat`, only when non-zero). Masks in the 1.5 Linux build:

| Hotkey id | Handler | Mask | Default key |
|---|---|---|---|
| 0x39 | `DebugToggleCameraModeMessage` (god cam) | 4 | Ctrl+Alt+V |
| 0x10 | `ToggleFlyingModeDebugMessage` (empty in release: does nothing) | 4 | Alt+F7 |
| 0x37 | `DebugMouseWorldPosMessage` | 0x20 | Ctrl+Alt+X |
| 0x7c | `DebugCopyMeshID` | 0x20 | Shift+O |

Every other hotkey (F9 position to chat, Ctrl+Alt+F framerate, ...) has mask 0 and works for every
account. Keys can be rebound freely in `Data/Gui/Default/Hotkeys.xml` (the client reads the loose
file at startup), but the patcher re-syncs that file to the server's copy, so a local edit is
undone by the next sync. Change it in the served client dir to keep it.
Chat GM commands are gated the same way: `CommandInterpreter_c::RegisterCommand(name, mask, ...)`
checks `stat:gmlevel & 0x%08x`, and free chat `stat:gmlevel != 0` (see the chat section above).
GM levels are bitmasks on the client but ordered levels on the server (`--devcmd-gm-level` 1,
API moderator 1, admin 2), so pick a value that satisfies both: 6 for god cam, 38 (2|4|0x20)
for every hotkey above, 2147483647 (all bits that keep the stat a positive int32) for everything.
Set it with `lmoxide-server --data-dir <data> account gm <user> <level>` on the server host (or
`PATCH /v1/accounts/{id}` `{gm_level}` with an admin session); it applies at the next login.

## Dimensions (servers per host)

The engine has Funcom's dimensions: `SetDimensionList` (`DimensionData_t`: id, name, language,
load, ruleset), `RequestDimensionList`, `ChangeDimensionCommand`, a dimension id in
`PlayfieldProxyData`. LMO's GUI never shows a dimension picker (`CharacterSelection.swf` and
`MainMenu.swf` don't use `m_Dimensions`), and `LocalConfig.xml` names one `UniverseAddr`. So
the game mode is picked by the universe port: one server listens on one per mode (7100
Progression, 7103 Maxxed, 7104 World Editor) and the patch server signs a `LocalConfig.xml` per
mode (PATCHING.md, docs/SERVER-ARCHITECTURE.md). Copies of a world: `PlayfieldProxyData`'s
`model_id` names the map, `running_instance` the copy (live sent keys apart from the map id).

## Client Lua hooks

`Data/startup.lua` runs at boot. Useful API: `flow.Login(u, p)`, `flow.CanEnterGame()`,
`flow.EnterGame()`, `flow.IsInGame()`, `flow.IsInPlay()`, `flow.IsDisconnected()`,
`DWEngine.StartCoroutine(fn)`, `debug.log(level, msg)`, `engine.GetLoginUsername()`.
See `Data/smoketest.lua` (Funcom's automated test) and `tools/client/startup.lua`.

## Tooling

See [DEVELOPMENT.md](DEVELOPMENT.md). When the client hits an assertion it opens a dialog that would
send a bug report to Funcom on close — kill the process instead (`pkill -x LMO.exe`).
`winedbg` (attach + `bt all`, see `logs/bt.txt` usage in history) gives backtraces of a stuck client. Highlights: `tools/test-run.sh` (with `LMO_AUTOPLAY=1`) for one
end-to-end cycle including a screenshot of the game window (`grim -T` works on hidden
workspaces); `tools/ghidra/decompile.sh` / `xrefs.sh` against the analyzed project.

- **Linux build with symbols**: the Linux client of the same version (1.5.557666, from
  lmo.files.aronwk.com) exports ~143k demangled symbols. `tools/re/linux_fn.sh -l REGEX` lists
  them; `tools/re/linux_fn.sh REGEX` disassembles with named call targets. Prefer it to the
  Windows exe for finding code; addresses differ.
- `tools/re/rdb.py` reads `RDB/RDBHashIndex.bin` (`types`, `ids T`, `find ID`, `get T ID`).
- `tools/client-keys.sh` types into the hidden client window (Hyprland `send_key_state`).
- `tools/re/pe.py`, `d.py <va> [bytes]` (disassemble with string annotations), `dispatch.py <string>`
  (find string xrefs and containing function), `vt.py <func>` (vtable containing a function).
  They need a Python venv with `pefile capstone` (and `protobuf` for `extract_protos.py`).
- `tools/re/extract_protos.py LMO.exe proto/` regenerates `proto/` from descriptors embedded in
  the exe.
- Receiver dispatch functions log `X::DispatchY() not possible, stream bad after '<arg>'`, which
  gives the argument names and read order; sender functions log their full C++ signature.

## NPC dialogues (Knubot) and quests

Recorded session; layouts from the client's ReadSubClass. Implemented in `knubot.rs`.

- **Texts**: the client's TDB (RDB 1030002 TDC2 blobs, per-language maps in 1030001; English 21):
  50002 dialogue texts, 50001 answers, 50300–50304 quest name/task/description/solved/goal,
  51000 NPC names (`tools/re/tdc.py`). A 50002 text is the server's script: `{tag}`s
  (changeguivisibility, movecameratoactor, movecameratopos, setactiveactor, moveactortopos,
  startfxpackageonactor, stopfxpackageonactor, addcinematicactor, clearcinematic, delay, spawn <quest>, resolvegoal
  <goal>, addtagtoplayer, teleportplayer[nosplash] `x z y <height> [r <deg>] [playfield]`,
  gameactiononnpc …) and `[Speaker]` lines.
- **Records** (header = the player; Knubot base = u16 1, ID32 npc): OpenChatWindow (u8 flags);
  AppendText (u32 1, remoteformat XML, u8 1, u32 0, i32 -1, f32 4, f32 20); AnswerList (u32 n,
  n × remoteformat); C>S Answer (u32 index); CloseChatWindow (u32 1, remoteformat 100/0);
  KnubotActorIIR / SpawnClientNPCIIR (record flag 1; u32 length + protobuf, proto/).
- **Item gifts** (`spawn <hash> 1 m`): the AddItem's ACG item carries the resource hash as its
  fixed32 `hash` (bytes = the 4 characters reversed: "SLXS" = `53 58 4c 53`). Text 823 (jail
  escape, LMO_Captures.cap 311.68 s): AddTag 4182; AddItem(104 backpack, -1, 443457 "XX_Item that
  gives Homestone", hash SLXS); AddServerShortcut(2, 103, 155998 Homestone); AddItem(110002, -1,
  bag 519409, hash 7LLT) and the Swashbuckler into the collection; the client answered
  AddShortcut(2, 103, 155998, 0). The Homestone spell was in the character's FullCharacter spell
  list already (LearnSpell 155998 after character creation, next to the potion's 104554).
  `GameCharInterface::BroadcastMessage(String)` (0x5d) shows the string as a FIFO message
  (GamecodeClient_t::BroadcastMessage -> FeedbackGUI FIFO mode 4); LMOxide uses it for the
  Homestone's refusal in Lost Creations (not recorded).
- **Running a text**: words before the first tag → AppendText antitag 0; then per tag: do it,
  AppendText antitag = tags done (the client cuts the text at its tags; antitag N shows segment
  N alone: Conversation.swf clears the window first, so each AppendText replaces the text).
  `startfxpackageonactor` / `stopfxpackageonactor <alias> <pkg>` are KnubotActor type 3 / 11
  (StartEffectPackage / StopEffectPackage: version 1, alias, effect_package; type 11 recorded 3×
  in LMO_Captures.cap). `delay` is a real wait. Before Open: KnubotActor type 6 for
  `playerActor` and `knubotOwnerActor`. After a text: AnswerList [next text's line (the 50001
  answer with the same wording), Goodbye (50001/0)]; an answerless next text is the epilogue
  on goodbye; ClearCinematicState before Close.
- **Owner**: live opened cinematics' windows with the invisible trigger NPC that owns them as
  the npc ("Cinematic Start Oops" (50000, 1991) for 206; LMO_Captures.cap: characters with
  monster data 51057, CARS group 5, npc_stats template = the dialogue's 51000 name id); LMOxide
  spawns those (spawns.rs `cinematic_owners`). The portrait follows `setactiveactor`; one naming
  an actor the same text just spawned (`addcinematicactor`, 206's Officer) reaches the client
  before the actor exists, is ignored and the portrait stays the owner's (the default "DJ"
  icon), so LMOxide holds it (and the tags after it) until 300 ms after the spawn (knubot.rs
  `ACTIVE_ACTOR_WAIT`). It must go once: the conversation window clears its text on every
  `setactiveactor` (Conversation.swf `ConversationWindow.SlotActiveCinematicActorSet`).
- **Portrait**: the conversation window shows the active actor's Icon stat (an NPC's
  npc_stats `icon`, a Flash file id; a player: its active minifigure's icon); 0 gives the default
  25278, the "DJ". Live sent icons for its story NPCs only (Video Game Guy 443659, Swashbuckler
  443660, the jail cinematic's owner 509131, Zeus, Pilot, Monster Scientist); the client's NPC
  templates (RDB 1000620, dynel type 30035) carry them as stat 79. Content: `render.icon`
  (tools/content/npc_icons.py).
- **remoteformat** `key` attributes: the client shows texts without them.
- A dialogue sent while the client still loads a playfield is lost.
- **Area quests** (quests.rs; LMO_Captures.cap, the client's writers `quests::operator<<`,
  `QuestGoal::WriteToStream`): start = MainQuestUpdateIIR_c (u32 1 add / 2 remove, main,
  current quest, container_len(n) + n × (u32 quest, u8 order countdown), NUL-terminated
  `<localized id=main category=50300>`, u32 1, u32 MainQuestType (5 story: gold compass, 1 area:
  silver), u32 1) then QuestFullUpdateIIR (u32 1, owner, Quest: u32 1, quest, 1, 0, 1, flags
  (0x40000002 area, 2 story), 1, main, first quest, u8 area, ID32 ×2, u32 1, time left, u64, u32,
  reward list (u32 n + n × 64 bytes: owner, quest, ResourceId (1000620, reward id), 16-byte
  decryption key, ResourceId (1000620, 0), key, u32 1, u32 1), empty list, u32, u64, main rewards,
  empty list, goals (u32 n + goals); u8 "new quest" popup). Goal: u32 1, type, owner, quest, goal,
  1, 0, bar max (+0x3c), solved count (+0x40), 3 ID32, 6 u32 (district, playfield, f32 x, z,
  radius, y: the minimap arrow), 3 u8, goal text, target name, u32 time left. Progress:
  QuestGoalIIR (quest, goal, 2, 0, amount added; 1 = done, the bar full). QuestUpdateIIR (quest,
  type, value): 0 timeout, 1/2 sensor volume, 3 pause (tracker hides), 4 unpause. Done:
  QuestGoalIIR 1, (QuestRewardUpdateIIR), QuestIIR_c 2, JournalUpdateIIR, QuestIIR_c 4,
  QuestCooldownIIR (u32 2, container_len(1), cooldown id, seconds), MainQuestUpdateIIR_c remove.
  The client polls QuestCooldownIIR (u32 4, empty) every ~15 s; live answered one u32 4 record
  per quest cooling down. A teleport (even within a playfield) makes the client forget quests.
  A goal with an `area` (LMOxide: the client's `Quest_*Complete` bounded areas) is done this
  way when the player enters that area while the quest runs, paused or not (no progress record
  first; not seen live).
- **Cinematics** (story.rs; LMO_Captures.cap): the 16 narrated story cinematics are client
  effect packages (CinematicState timeline, camera paths, narrator, TDB 50000 subtitles). The
  server starts one with `EffectPackageIIR` to the player: identity = the player, named target
  ID32 (0, 0), u32 package, empty hook and stop strings, f32 0, u8 0, u32 instance, 3 × f32 0, u32
  spell 0 (live: 635608 game intro and 636984 Pirate World intro, each in the same PassBlob batch
  as the server's CharInPlayIIR_t answer on arrival). The tutorial ending (636508) the client
  starts itself (Client_CrystalCompass). Video Game Guy's dialogue 812 followed the Pirate World
  intro 38.5 s later.
- **Talking heads**: TDB 50000 pushers are keyed by lore tag; the client shows one when the
  server adds its tag (AddTag; client Lua 1597 "shows the tutorial talking [head]").
- **Story quests** (story.rs, with quests.rs' records): QuestGoalIIR (u32 quest, goal, 1, 0, 0), QuestIIR_c (u32 1,
  event 2 completed / 4 removed, quest, 0), JournalUpdateIIR / QuestRewardUpdateIIR (proto),
  MainQuestUpdateIIR_c and QuestFullUpdateIIR (decoded by `tools/re/quest_record.py`, from the
  client's writers). Definitions in RDB 1000104 (QuestGiverList: main quests, quests, goals
  with their names and the hashes of `spawn <quest>` / `resolvegoal <goal>`).
  - Recorded chain (main quest 45, the tutorial and Pirate World): 279 S1M7 → 78 WPZW → 186
    JDIM → 79 B00R → 185 MJ0R; MainQuestUpdate lists all 22 quests of 45 with a u8 order
    (descending: 279 = 21, 78 = 20, 186 = 19, 79 = 18, 185 = 17, ...). On a quest's last goal:
    QuestGoalIIR, QuestIIR 2, JournalUpdateIIR, QuestIIR 4, then the next quest's
    QuestFullUpdateIIR.
  - A story QuestFullUpdateIIR differs from an area quest's: flags 2 (not 0x40000002), u8 0,
    the two ID32 = (52000, playfield the player is in), (52000, its super-region) (TDB region
    names), the step's own rewards in the first reward list (462445 on 177, 80, 178) and the
    line's reward (462486) in the second, trailing u8 0 (no popup). A goal's marker can name a
    district (u32 TDB 51200 id first, then the name as `<localized category="51200">`).
  - JournalUpdateIIR of a story step: the quest with distance = its countdown and repeat count 1
    (area quests: 0, 0); the first one of a line comes as added_main_quest with the region
    names (52000 playfield / super-region), later ones as added_quest.
  - The journal is only read by the teleport windows (ASTeleportInterface::AddConditions:
    `required_quest_task_hash` -> HasEverCompletedQuest), the Lost Creations entry window
    (ASEndlessPlayfieldsTeleportInterface::AddConditions), the client's quest-giver checks
    (IsMainQuestAvailable) and the unused journal GUI (QuestJournalHub_c; 1.5 ships no SWF for
    it). The World Map doesn't check it; no client Lua calls `hasdonequest`.
  - Goal types (`quests::*QuestGoal::GetGoalType`): 2 escort, 5 create item, 7 target item,
    8 find character, 9 locate district, 10 put item on item, 12 destroy character, 19 put item
    on character, 20 give item to character, 21 talk to character, 22 external trigger, 23 get
    item, 25 destroy destructible. Generic part: u32 1, type, owner, quest, goal, 1, 0, 1, 0,
    3 ID32 (destroy character: the target as (70099, 4-char hash), e.g. "1TZO"), 6 u32 (locate
    district: 51200 district name, playfield, then 4 f32 for the minimap arrow, the last ~ the
    height), 3 u8, string (50304 goal text), string (51000 NPC / 51200 district name), u32
    time left.
  - What resolved the recorded goals: 330 (destroy character 1TZO) in the fight with
    Dreadleg; 116 (locate district, "Travel to the Pirate World") 0.06 s after arriving in
    4600; 229 (locate district) walking near the cannon; 117 and 229 also by text 211's
    `resolvegoal`; 228 by text 126. The NPC hashes and district areas aren't in the client
    data, so those triggers can't be matched without guessing.

## Character creation and tutorial (tutorial.rs)

The recorded session is a new character being created and playing the whole tutorial (notes:
`research/lmoxide-notes/tutorial.md`, `story_1300.txt`).

- Creation screen: the launcher offers "Create character" only when UpdateClientPlayerData's
  character map is empty. CharacterSelection.swf (hero carousel, three name wheels) stores the
  pick in the native `ASCharacterCreation`; `CreateCharacterWithData` carries an empty map (live
  too). Every game mode uses it: characters are named on this screen only (never after the login
  name), and a character still on it has an empty name (it isn't listed).
- Live sent the new character to the creation playfield 4000 (GUI hidden, no minifigure),
  `SetIsFirstLogin(1)`, and after CharInPlay a `GameActionListIIR_t` (u32 1, u32 0xcfed
  StartClientSideScryScript, u32 seq, u32 4, u32 0, u32 n + n (key, value): (725,1) (726,0)
  (754,1) (761, script 156092 "Login_SetupChar_Client"), u32 0, u32 0, u32 0, u8 0). The script
  sets `character_selection`, and the client sends GameCharAgentProject 7
  `SetCharacterCreationData(nick, first, last, u32 set)`. The answer: AddItem of the set's
  minifigure (RDB 1010700/1: 0 Bumblebee Girl 195928, 1 Roman Commander 317609, 2 Plumber 50715)
  into team slot 6, `SetNameIIR_t` (u32 3, u8 1, u8 1, string nick),
  `SignalCreatePlayerCharacterResult(0)` (non-zero: failed), `TeleportStarted`, a teleport to
  1300 (67.1, 47.6, 217.9). Names belong to one account (another account's character may not
  have it). The screen closes as soon as the name is sent (CharacterSelectionController
  `SlotNameSelected`), and nothing in the UI listens to a failure
  (`SlotCreatePlayerCharacterResult` 0x14b696e emits `SignalCreateCharacterFailed(code)`, which no
  script connects). The name and set are picked in the launcher before login and kept in the
  native `ASCharacterCreation`, so the creation script would only send the same name again, and
  the client's own rename prompt (PlayerInterface `CharacterNeedsNewName`) is a stub in 1.5
  (`FlowControlModule_t::SlotCharacterNeedsNewName` 0x113f49c only asserts; no Flash module
  listens to `AccountManagement.SignalCharacterNeedsNewName`). So a taken name keeps the first
  name and nick and gets the next free surname on the creation screen's surname wheel (RDB
  1010700/1 LastNames, `data/creation_names.json` from tools/re/extract_creation_names.py);
  creation succeeds and the player is told in chat once in the world ("X was taken: you are Y").
  An invalid pick (bad set, empty nick) is answered 1 and the player disconnected with the reason. Unused: PlayerInterface
  `CharacterNeedsNewName(inst, reason, name)` -> PlayerAgent `RenameCharacter(inst, name)` (the
  character list's rename flow).
- Tutorial: six invisible trigger NPCs ("Cinematic Start ...") start Video Game Guy's dialogues
  as the player walks past; dialogue tags call server script 599417 with `String1=<step>`
  (DreadlegSpawnPirate, SpawnAmbush, SpawnAmbush2 spawn the Scallywags at AI_Combat1, 2-4, 8-10).
  Boss music: `ScryScriptIIR_c` (u32 len + protobuf {1:5, 2:2, 3:0, 4:"CombatMusic_Boss",
  5:"Default", 6:{1:0, 2:0}}; "CombatMusic_Stop" with 5 empty). After Captain Dreadleg: music
  stop, teleport inside 1300 to Cine_Player1, the last dialogue ends `addtagtoplayer 4121`, and
  the client's world map tutorial follows; clicking Pirate World sends
  `TeleportWindowBypass(74, 4600)`.
- `TutorialShown(tag)`: the client saving a tutorial tip; live answered `AddTag(tag, 0)`.

## Smashables

The DestructibleFullUpdateIIR_c tail must carry the maximum health (recorded crates: health 1,
maximum 1, f32 1.0, ..., f32 1.0): with a maximum of 0 the client's Client_GenericDestructible
script never played the smash (event 451 on Health 0) and the crate only vanished at its
respawn.

## Encounters (encounter.rs)

Arena doors: `UpdateSimpleDynelIIR_c` u32 0, u8 hidden, u8 1, u8 0, u8 1 (recorded: VisualOpen
hidden and VisualClosed shown when the tutorial boss fight starts, VisualClosed hidden after).
Boss music: the `ScryScriptIIR_c` messages under "Character creation and tutorial". Areas,
doors and what is inferred: docs/TUNABLES.md "Encounters", research/lmoxide-notes/world-events.md.

## Hit reports

The recorded server never sent `CombatLogIIR`; it reported every hit with `AttackResultIIR`
(u32 length + AttackResultIIRProto: entries {attacker, target, AttackResult {damage f32,
damage_type 1000, result, levels, critical, killing_blow, attack_type}, template_id = hit nano},
command_queue_id). With the caster's running MagicCommand's server id (BCC 4 reply proto field
3) the record's identity is the caster and the result is queued on that command
(`MagicCommand_c::QueueAttackResult`; `PlayAttackResult` applies it and fires the spell's
"ontick" hook); with 0 the identity is the target and it applies at once. LMOxide still sends
`CombatLogIIR` (known to show the damage numbers): a test switching to AttackResultIIR (id 0)
showed no numbers in a crowd fight, though that screenshot test was inconclusive. Switching
needs the server command id in the player's BCC 4 replies first.

## Enemy casts (npc_spells.rs)

Recorded (tutorial Scallywags and Captain Dreadleg, 4600 Musketeers): an enemy's cast is a
`BehaviorControlCenterIIR_c` MagicCommand on the enemy (action 4, CommandMessage proto with
bcc_action_id 605, server command id, target = the player, or the enemy itself for Dreadleg's
spin; then u32 0, u32 spell, ...), then action 10 when it strikes. Melee hits came as
`AttackResultIIR` on the player (attacker the enemy, template = the spell, command_queue_id =
the command's server id); the spin added a `MagicBuffIIR_c` self-snare on the boss and an
`AreaFormulaIIR_t` (nano 238133) every tick, and ended with BCC action 7 (twice) and the
"tired" stun buff (300 cs). Shots: `UpdateMessage` + `CoreProjectileFullUpdateIIR` (caster the
enemy, target the player, the spell's projectile item, e.g. 197369 for XX_Shot 197370), then
the hit as `AttackResultIIR` (template = the item's hit nano, e.g. 197368) and
`CoreProjectileIIR` on the enemy: u32 1 (HitTarget), ID32 projectile, ID32 target, position.
An enemy's lobbed shot that came down on nobody (Captain Dreadleg's bomb) ends with
`CoreProjectileIIR` u32 6 (DestroyOnPosition), ID32 projectile, position from LMOxide (not
recorded: what a player's own client reports for its lobbed shots), so the clients play the
item's `on_projectile_destroyed` part there.
Which spells a monster has was server-side (NPC templates); data/npc_spells.json
(tools/re/extract_npc_spells.py) holds the recorded ones and name matches (docs/TUNABLES.md).
LMOxide still reports hits with `CombatLogIIR` + Health (see "Hit reports").

## Projectiles in the client (projectile.rs)

From the Linux build (2026-10-26):

- **Flight** (`ProjectileStraightLineMoveTask`): a straight shot starts at the full update's
  start and flies towards its end point at its speed (m/s) until it is the full update's maximum
  distance from the start (i32, metres; 0: the spell's AttackRange / 100,
  `CoreProjectileFullUpdateIIR::Transfer`). The end point only gives the direction; the target is
  used (its chest) only when the end point is (0, 0, 0), so shots never home in. Flag 0x40 keeps
  it on the ground (`SnapToGround`).
- **Hits** (`ProjectileMoveTask::TryHitDynels`): only the caster's client tests them
  (`CheckCollision`: the caster is the client's character), in steps no longer than the radius.
  A character is hit when the shot's centre is within the projectile's radius + the character's
  horizontally, and within 2 × that + 1 m vertically. Projectile radius
  (`CoreProjectile::InitFromItem`) = max(0.5, CharRadius × MonsterScale of the projectile item,
  stats 421 and 360 each / 100, MonsterScale 0 counting as 1); a character's
  (`SimpleChar_t::UpdateMonsterScale`) = CharRadius / 100 × MonsterScale / 100, at least 0.1.
  tools/re/extract_projectile_sizes.py writes the items' radii.
- **Orbiting** (`ProjectileOrbitingMoveTask`, move type 3): the full update's target
  (CoreProjectile +0x244, `GetTarget`) is the centre, re-read every frame, so the shot follows
  it. OnStart: offset = the full update's local offset (+0x290) + Z × (target's +0x5c + the
  projectile's +0x5c, their radii); angle = the start angle around y (+0x288, radians); rate =
  speed × π / 1.8 (the action's Speed in degrees a second). Each frame: angle += dt × rate, and
  the position is the centre + the offset turned by the angle around +Y (a quaternion). The
  task never ends by itself: the server despawns the shot. Live (2016 capture, the Sad Clown's
  clouds): item 222206, type 3, caster the player, target the anchor, end (0, 0, 0), speed 2.0,
  spell 222171/222197/222198 with start angles (0, 0/2.094/4.189, 0) and offset (1.5, 0.5, 0),
  attractor, ricochets, chains and max distance 0.
- **Dodge** (not used): the client has dodge hotkeys (`CoreHotkeyDispatcher::MovementDodge*`,
  `DoDodge`) that call `SimpleChar_t::ToggleDodge`, which sends `ToggleDodge(u32 direction)`
  (GameCharAgentProject sender method 16) unless a flag at `SimpleChar_t+0x3ef` says otherwise.
  It also has an `ActiveDodgeMoveTask` (move task 14: a PathMoveTask plus extra fields) and
  `CoreCharacter::SetDodgeSpeed`. The server ignores `ToggleDodge`; whether live used it, and
  for what (perhaps immunity during some abilities), is unknown.
