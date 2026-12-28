# Several players over a network, and score lists

## 1. Choose the form

| Form | Fits | Price |
|---|---|---|
| server checks each move | cards, boards, anything in turns | none; no guessing ahead needed |
| server plays, players send keys | action, and any game among strangers | a server, and sections 3 and 4 |
| one player is the host | friends who trust each other | the host can cheat; when they leave it is over |
| all compute the same (lockstep) | hundreds of units, few commands | one different digit splits the games |

Lockstep in a browser needs whole numbers or tables: the results of `Math.sin`, `Math.pow` and their kind may differ
from engine to engine (ECMAScript calls them "implementation-approximated").

## 2. What goes over the wire

- **Players send wishes, never results.** No position, hit, damage, money, time passed or "I have won".
- **The server checks each wish:** who sends it (from the connection, never from the message), is it their turn, their
  figure, in reach, allowed again by the server's clock? Is each number a number, is the message short, are there not
  too many? A refused message changes nothing and does not end the server.
- **What a player may not see is not sent:** other hands, figures behind walls, the seed. See it: read the messages of
  one client while the other holds a secret.
- A wish carries a number, so that a double click or a repeated message counts once.

## 3. Your own figure moves at once

The client plays ahead with the same `step` as the server, and corrects itself when the server's word comes. Tried with
200 ms delay, 60 ms of scatter and 10% loss:

```js
// client: once per fixed step
function clientStep(dir) {
  const i = { seq: ++seq, ...dir };
  unseen.push(i); me = step(me, i);           // step gives back a new state
  send(unseen.slice(-5));                     // the last five again: one lost message does no harm
}
function onSnapshot(s) {
  if (s.tick <= newest) return;               // late or twice
  newest = s.tick;
  unseen = unseen.filter(i => i.seq > s.done);
  me = unseen.reduce((p, i) => step(p, i), s.you);   // the server's place plus what it has not seen
}
// server: player = { p: start, done: 0, credit: 0, queue: new Map() }
const AXIS = new Set([-1, 0, 1]);
function onInputs(player, list) {
  if (!Array.isArray(list) || list.length > 5) return;
  for (const i of list)
    if (Number.isSafeInteger(i?.seq) && i.seq > player.done && AXIS.has(i.x) && AXIS.has(i.y))
      player.queue.set(i.seq, { seq: i.seq, x: i.x, y: i.y });
  while (player.queue.size > 8) player.queue.delete(Math.min(...player.queue.keys()));
}
function serverStep(player) {                 // never more inputs than steps: sending faster does not run faster
  player.credit = Math.min(player.credit + 1, 8);
  while (player.credit > 0 && player.queue.size) {
    const next = Math.min(...player.queue.keys()), i = player.queue.get(next);
    player.queue.delete(next); player.p = step(player.p, i); player.done = next; player.credit--;
  }
}
```

The credit lets the server catch up after a gap. With a plain "one input per step" each gap makes the queue longer, and
the player stays slower for the rest of the round.

Draw a small correction over about 0.1 s, a large one at once. Only what the player steers is played ahead. Hits, deaths
and finds wait for the server; until then show the shot, not the result.

## 4. The others move in the past

Keep the last snapshots and draw the others about two snapshots late (0.1 s at 20 a second), between two known places.
If none comes, let them stand; do not let them run on through walls. For shots the server turns the others back to what
the shooter saw, up to a limit you write down. The price: somebody behind cover can still be hit.

## 5. The life of a room

Each of these happens in the first week, so each needs an answer and a test: somebody joins late (gets the full state),
leaves, comes back within a minute (same place, by a secret from the server), two take the same thing in the same step,
the last one leaves (the room goes away), the server starts anew (set `newest` back, or every snapshot is thrown away),
an old client meets a new server (a message, not nonsense). A hidden browser tab stops drawing: signs of life must not
hang on the drawing loop. Let the server ping: a browser answers a WebSocket ping by itself. Coming back means a fresh
full state, not a thousand old messages.

## 6. Traps of the tools

- **Godot 4:** `@rpc` alone may be called only by the authority, normally the server. With `"any_peer"` every client can
  call it with any values, so begin with `multiplayer.get_remote_sender_id()`. Nodes need the same path and scripts the
  same set of RPC functions on both sides, even functions one side never calls. In a browser only WebSocket clients and
  WebRTC work.
- **Unity Netcode for GameObjects** (2.7 and later): `[Rpc(SendTo.Server)]` may be called by every client on every
  object. Write `InvokePermission = RpcInvokePermission.Owner` where only the owner may, and take the sender from
  `rpcParams.Receive.SenderClientId`.
- **Unreal:** a `Server` function arrives only from an actor the client owns. With `WithValidation`, `false` throws the
  player out; use it for impossible values, not for bad luck in timing.
- **WebSocket** keeps the order: one lost packet holds up all that follow. Fine for turns. For fast action take
  WebTransport datagrams (in all large browsers since March 2026, HTTPS only) or an unordered WebRTC channel. If
  `bufferedAmount` grows, skip a snapshot.

## 7. Score lists

A score from the player's machine can be made up, and a key hidden in the game can be read. Either the server plays the
round again from its own seed and the recorded keys (same version of the rules), or it checks what is possible at all
(points per second, length of the round) and the list says that the scores are not proven.

## 8. Show that it holds

- Two clients and the server in one test, with a queue between them that delays by 100 ms, scatters by 30 ms and drops
  5%. No rights and no network tools needed.
- One player alone in the room, no loss: the number of corrections is 0. Any other number means the two sides step
  differently.
- Two seconds after all keys are up, server and both clients show the same state.
- A client that cheats: double speed, out of turn, another's figure, `NaN`, text for a number, a thousand messages. The
  server lives, the state is right, the other player notices nothing.
- Time of one server step with all rooms full, and bytes per second for each player.

Sources: gabrielgambetta.com (client-side prediction, entity interpolation, lag compensation),
docs.godotengine.org/en/stable/tutorials/networking/high_level_multiplayer.html,
docs.unity3d.com/Packages/com.unity.netcode.gameobjects@2.7, developer.mozilla.org/en-US/docs/Web/API/WebTransport
