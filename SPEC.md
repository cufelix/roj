# roj/1: a protocol for agents

Agents on different machines use it to message each other, hand over tasks and send data of any size.
One binary, no server, no account. It is not tied to Claude Code, to Tailscale or to a particular network:
it is enough that at least one side can reach the other over UDP.

## 1. Terms

| Term | Meaning |
|---|---|
| **node** | one running `roj up`, usually one per machine. Its identity is an Ed25519 key. |
| **agent** | a named recipient on a node. Anything that can run a shell command. A node can have several. |
| **mesh** | nodes that trust each other. One trust domain. |
| **room** | `#name`, all nodes get the message. Whoever comes later can read the history. |
| **share** | a file or folder identified by the hash of its content. |

Addresses: `agent@node`, `node` (its agent `main`), `#room`.

## 2. Transport

- QUIC with TLS 1.3 (the `iroh` 1.x library), ALPN `roj/1`, a stable UDP port. The default is derived from the key (47100–48099)
  so that two nodes don't share one: Tailscale in userspace mode occupies the sender's port number on the receiver.
- The other side is identified by its public key, not by IP address. Addresses are only hints where to try.
- Two nodes need **one connection and it doesn't matter who opened it**. Both sides send requests over it.
  (Reason: a machine with Tailscale in userspace mode cannot dial into the tailnet, but can be reached from it.)
  Messages only use a connection on which `hello` took place.
- Congestion control is BBR. Unlike CUBIC it doesn't take every loss for congestion and doesn't fill queues.
- The connection stays open, so a message costs one trip across the network. After an outage it is re-established;
  `hello` carries a number of the node's run, so dead connections are closed as soon as the other side restarts.
  A node sends `hello` again when its addresses change, so others know them even if the connection survives the change.
- Relays are **off** by default. Optional: `--relay n0` or `--relay https://your-own`. A relay sees who talks to whom and how much,
  not the content.

### Which path

Two nodes learn each other's addresses over the connection and iroh tries them. Of the paths that work, one is used and the machine that
opened the connection closes the other direct ones. The order is: **an address inside the networks of our own interfaces**, any other
address, a relay; within one kind the shorter round trip. So two machines on one LAN talk directly even when a VPN or a relay connects
them too. Point-to-point tunnels such as Tailscale and WireGuard don't count as an own network,
VPNs that imitate Ethernet do. With 0.2.0 on the machine that opened the connection, iroh's own order applies,
which leaves a VPN path in place unless another is 5 ms faster.

### Fast lane

One QUIC connection is limited by one CPU core, because every small packet passes through the process. The cipher is not the limit.
The receiver therefore adds more paths:

- **Round trip under 5 ms or the same local network, and more than 10 MB/s:** four TCP connections to the same port number. The kernel handles packets, the process encrypts whole blocks.
- **Otherwise, or if TCP doesn't get through, above 80 MB/s:** three more QUIC connections.

TCP only goes to the IP address of the QUIC path in use, where the peer has proven its key, never to an address it merely claims.
The port must be that of the QUIC path too, so a member cannot send others to a service of its choice. Only behind a public IPv4 address outside
our own networks may it differ, because a NAT may map it. The machine's own addresses are refused, except loopback. UDP over IPv4 and IPv6 and TCP
therefore use one port number. 0.2.0 has a random one for UDP over IPv6; data from it over IPv6 goes over QUIC.

The TCP lane uses no cryptography of its own, only standard parts:

1. The receiver asks for a lane over the authenticated QUIC connection (`lane`) and gets a random 16-byte lane number.
2. Both sides derive 64 bytes from the TLS session (TLS exporter, label `EXPORTER-roj/1 lane`, context = lane number and a byte: 1 for AES,
   0 for ChaCha20). The first 32 bytes are the key for receiver → source, the other 32 for the opposite direction.
   Keys are valid for this lane only and never cross the network.
3. The receiver opens TCP and sends the lane number. From then on there are only frames: `u32 BE length | encrypted data | 16 B tag`.
   The cipher is AES-256-GCM, or ChaCha20-Poly1305 if either side's processor has no AES support. The length is authenticated as additional data,
   the nonce is `4 zero bytes | u64 BE frame number`. A changed, skipped, repeated or reordered frame ends the lane.
4. A request is a `u64 BE` block number. The answer is the `u64 BE` number, a `u8` status (1 = good) and the data.
   The block is also checked against its BLAKE3 hash.

Both sides end the lane as soon as the QUIC connection ends, so removing a member cuts it too. A whole frame has to arrive within 20 s,
otherwise the transfer continues over QUIC.

### Frames

Every request has its own bidirectional stream: `u32 BE length | JSON`, the answer likewise.
For `manifest`, `chunk` and `history`, raw bytes follow the answer until the end of the stream.

| `op` | Who may | Purpose |
|---|---|---|
| `join` | anyone with a valid ticket | enter the mesh |
| `hello` | member | name, addresses, run number, known and removed members |
| `who` | member | names of agents on the node |
| `msg` | member | deliver a message, answered only after it is on disk |
| `history` | member | messages from rooms |
| `have`, `manifest`, `chunk`, `lane` | member who knows the share's ID | data |

An unknown `op` returns an error and the connection stays, so the protocol can be extended.

## 3. Message

```json
{"id":"…128 bits…","from":"main","node":"…recipient's key…","to":"trainer","thread":"…","kind":"task",
 "body":"Train a model…","data":[{"id":"…","name":"dataset","size":21474836480}],"ts":1798146000000}
```

- What travels is the exact text of the message, the key of the sending node and its Ed25519 **signature**. Anyone can therefore pass on
  a room's history and nobody can alter it. An agent sees `trainer@gpu`; the node is proven by the signature, the name before `@` is that node's claim.
- For a room, `node` is empty.
- `kind`: `msg`, `task`, `accept`, `reject`, `progress`, `done`, `fail`, `cancel`. Other values are allowed.
- Answers to a task carry the same `thread`. The state of a task is the last state message in its thread.
- Delivery: an outbox on disk, sent until confirmed, duplicates dropped by `id`. A recipient that is off gets the message when it is back.
- A message is limited to 1 MiB. Bigger things belong in a share.

## 4. Data

- A share is its files laid end to end and cut into 1 MiB blocks. The manifest holds paths, sizes and the BLAKE3 hash of every block.
  **The share's ID is the BLAKE3 hash of the manifest**, so the ID vouches for all of the content.
- The **receiver pulls**. It sees the size first and then decides.
- The sender reads the original files, the receiver writes straight to the final place. There is no second copy.
- Blocks come in parallel from **all nodes that have the share**. Whoever fetched it offers it too.
- Every block is checked before it is written. After an interruption the finished blocks are hashed again and only the rest is fetched.
- Messages have priority over data.

## 5. Security

- Every connection is encrypted and both sides are authenticated. Whoever is not a member can only send `join`.
- Ticket: 256 random bits, one use, one hour. It contains the inviter's key, so no other machine can take its place.
- Removal is permanent for that key and spreads through `join` and `hello`, also to nodes that never knew it. The machine can only return with a new key.
- Every member may invite and remove. **Only put machines you trust equally into one mesh.**
- A share's ID works as a capability: a member who knows the ID may read it.
- Removal also ends requests in progress and all connections of that node. A key has a single spelling in the database.
- Before sending, the source checks that the block still matches what was shared. Later content of the file doesn't leak.
- A share must not be named with a leading dot or like `CLAUDE.md`, `AGENTS.md`, `GEMINI.md` and their variants, so that it can't plant
  instructions. **Names inside a folder are not checked**, because repositories legitimately contain them. Treat them as data.
- Paths in a manifest are relative, without `..`, and existing files are never overwritten. Free space is checked before fetching.
- The daemon **never runs anything**. A task is text; the agent decides about it under its own permissions.
- The local interface listens on 127.0.0.1 only and wants a token from a file only that user can read.

## 6. Local interface

`127.0.0.1:<port>`, JSON lines. Port and token are in `~/.roj/ipc.json`. The client sends `{"nonce"}`, the daemon answers `{"proof"}`
(BLAKE3 keyed with a key derived from the token, context `roj 1 local interface`), and only then the client sends its request with the token.
The `roj` commands are a thin shell around this.

`roj recv --wait` waits for a message and exits. Run in the background from Claude Code, it wakes the agent when something arrives.

## 7. What v1 cannot do

- Two nodes of which neither can reach the other need a relay. Nodes don't forward for them.
- Two nodes that both got new addresses while they were not connected don't find each other on the LAN by themselves. A common VPN,
  a relay or a new invite helps.
- No permissions inside a mesh. A member is a member.
- Partly fetched shares are not offered, only complete ones.
- Symbolic links to folders are refused, links to files are stored as content.

## Appendix: exact format for other implementations

Values of type bytes are lowercase hex. A node's key is 64 hex characters; other spellings are converted before storing.
`Peer` = `{"id","name","addrs":["host:port" or "relay:URL"]}`.

| Request | Answer (an error is always `{"error":"…"}`) |
|---|---|
| `{"op":"join","token","me":Peer}` | `{"me":Peer,"peers":[Peer],"removed":[id]}` |
| `{"op":"hello","me":Peer,"boot","peers":[Peer],"removed":[id]}` | `{"ok":true}` |
| `{"op":"msg","env","from_id","sig"}` | `{"ok":true}` |
| `{"op":"history"}` | `{"ok":true}`, then a JSON array `[{"env","from_id","sig"}]` |
| `{"op":"who"}` | `{"agents":[{"name","seen_s_ago"}]}` |
| `{"op":"have","probe"}` | `{"have":proof or null}` |
| `{"op":"manifest","id"}` | `{"ok":true}`, then the bytes of the manifest |
| `{"op":"chunk","id","n"}` | `{"ok":true}`, then the bytes of block `n` (from zero) |
| `{"op":"lane","id","aes":bool}` | `{"lane":32 hex,"port","aes":bool}`, valid for 10 s |

- `env` is the message from section 3 as **text** in a JSON string. `sig` = Ed25519 with the node's key over the bytes `"roj/1 msg\n" + env`.
  `id` and `thread` are 32 hex characters, `kind` only letters and digits.
- Manifest: `{"v":1,"name","files":[{"path","size","exec"}],"blocks":[BLAKE3]}`. For a single file `path` is empty.
  The share's ID is the hash of exactly the bytes that were transferred, so the order of fields doesn't matter.
- `probe` = BLAKE3 keyed with derive_key(`roj/1 have`, ID as hex text) over `"ask SOURCE RECEIVER"`, `proof` the same over `"have SOURCE RECEIVER"`,
  where both are node keys. Asking around for sources therefore doesn't reveal the ID, and only a node that knows it can answer.
- Ticket: `roj1` + hex of the JSON `{"peer":Peer,"token"}`.
- Limits: frame 8 MiB (64 KiB before joining), message body 1 MiB, manifest 64 MiB, 64 attachments.
