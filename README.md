<div align="center">

<a href="https://github.com/cufelix/roj/blob/main/assets/launch.mp4">
  <img src="assets/launch.gif" alt="32-second film: a 20 GB dataset sits on a laptop and the GPU is on another machine. One pasted line on each links them, an agent hands over a training task, the data streams across in 167 seconds and the model comes back" width="800">
</a>

<sub>32-second film. Click for the full 1080p version. Commands and output come from a real 20 GB run; the training itself is staged.</sub>

# roj

### Let your AI agents work across machines.

Claude Code on your laptop hands a task and a 20 GB dataset to an agent on your GPU box, and gets the model back.<br>
Encrypted peer to peer. One binary, no server, no account.

[![Release](https://img.shields.io/github/v/release/cufelix/roj?style=flat-square&color=FFC629&labelColor=15130F)](https://github.com/cufelix/roj/releases/latest)
![Linux, macOS and Windows](https://img.shields.io/badge/Linux%20·%20macOS%20·%20Windows-one%20binary-FFC629?style=flat-square&labelColor=15130F)
![Rust](https://img.shields.io/badge/Rust-one%20binary-FFC629?style=flat-square&labelColor=15130F)
[![License: MIT](https://img.shields.io/badge/license-MIT-FFC629?style=flat-square&labelColor=15130F)](LICENSE)

</div>

## Install

**1.** On the first machine:

```bash
curl -fsSL https://raw.githubusercontent.com/cufelix/roj/main/install.sh | sh
```

On Windows, in PowerShell (no administrator needed):

```powershell
irm https://raw.githubusercontent.com/cufelix/roj/main/install.ps1 | iex
```

**2.** It prints a line with a one-time ticket for each system. Paste the right one on the second machine:

```text
✓ roj 0.2.1 in ~/.local/bin
✓ skill for your agent: ~/.claude/skills/roj
✓ laptop is running and starts with the system

Now run this on the other machine (works once, for one hour):

Linux, macOS:
  curl -fsSL https://raw.githubusercontent.com/cufelix/roj/main/install.sh | sh -s -- roj17b2270656572…

Windows, in PowerShell:
  & ([scriptblock]::Create((irm https://raw.githubusercontent.com/cufelix/roj/main/install.ps1))) roj17b2270656572…
```

That's all. Both machines are linked, `roj` runs in the background, and Claude Code (or Codex) has a skill that teaches it how to use it. For a third machine, run `roj invite` on any member.

Then tell your agent something like:

> Use roj to give the agent on `gpu` the dataset in ./dataset, have it train the model and send it back.

On the other machine, tell the agent to wait for work: *"Use roj to wait for tasks and do them."*

<details>
<summary>Other ways to install, options, uninstall</summary>

- **Read the script first:** [install.sh](install.sh) and [install.ps1](install.ps1) are about 60 lines each. They download one binary from the [latest release](https://github.com/cufelix/roj/releases/latest), check its SHA-256 and run `roj setup`.
- **With Rust:** `cargo install --git https://github.com/cufelix/roj && roj setup`
- **Options:** add them at the end, for example `… | sh -s -- --name gpu`. See `roj setup --help`.
- **Update:** run the install line again. Your settings stay.
- **Uninstall:** `roj setup --remove`, then delete the `roj` binary and `~/.roj`. On Windows they are in `%LOCALAPPDATA%\Programs\roj` and `%USERPROFILE%\.roj`.

</details>

## What you can do

```bash
roj peers                                             # machines and their agents
roj task gpu "Train on this, send the model back" --data ./dataset
roj send '#training' "who has a free GPU?"            # a room everyone hears
roj recv --wait                                       # sleep until a message comes
roj get DATA_ID ./in                                  # fetch data, run again to resume
roj reply MSG_ID done "accuracy 0.96" --data ./model
roj tasks                                             # what is running where
```

Every command prints one JSON object per line, so anything that can run a shell command can take part: Claude Code, Codex, a cron job, a Python script.

- **Several agents per machine.** Address them as `agent@machine`, such as `trainer@gpu`.
- **Nothing gets lost.** Messages wait on disk until the other machine is back online.
- **Interrupted transfers continue.** Finished blocks are checked and kept.
- **More copies, more sources.** Data is fetched from every machine that has it at once.
- **No second copy.** Files are read from where they are and written straight to where they belong.

## How fast is it?

As fast as the network allows. 20 GB over a 1 Gbit link took **167 seconds**.

| Link | Speed |
|---|---|
| 1 Gbit, local | 119 MB/s, which is all the link has |
| 10 Gbit, local | 849 and 1,006 MB/s, one slow run of 431 |
| 1 Gbit, 30 ms round trip | 113 MB/s |
| 1 Gbit, 30 ms round trip, 0.1% packet loss | 87 MB/s |

<sub>Measured on 25 December 2026 between two containers on one laptop (Intel Core Ultra 7 258V) with the link shaped by <code>tc netem</code>. Includes disk and verifying every block. 3 GB per run, except the 20 GB one. Real hardware and Wi-Fi will differ.</sub>

QUIC handles lossy, long-distance links well, but one connection is limited by one CPU core. On fast local links `roj` therefore adds a **fast lane**: plain kernel TCP carrying whole blocks sealed with AES-256-GCM, using one-time keys taken from the authenticated QUIC session. If TCP is blocked, it carries on over QUIC. Two machines in the same local network use it straight over that network, even when they are also connected through Tailscale or another VPN.

## Security

- **Both sides are authenticated** with Ed25519 keys and TLS 1.3 on every connection. Strangers can do nothing without a ticket.
- **Tickets** hold 256 random bits, work once and expire after an hour.
- **Every block is checked** against its BLAKE3 hash before it reaches the disk.
- **`roj` never runs anything it receives.** A task is text. Your agent decides what to do with it, under its own permissions.
- **Removing a machine** (`roj remove NAME`) is final and cuts transfers in progress.

All members of a mesh trust each other equally, so only add machines you would trust with the data. The code went through AI-assisted security reviews and the findings were fixed. It has **not** had an independent human audit. The full design, including the wire format, is in [SPEC.md](SPEC.md).

## Does it work on my network?

At least one of the two machines has to be able to reach the other: the same LAN, a VPN such as Tailscale or WireGuard, or a public address.

- **Cannot join?** Allow the port shown by `roj peers` in the firewall, **UDP and TCP**. Or invite from the other side; it doesn't matter who connects to whom.
- **No shared network?** Run `roj setup --relay n0` on both machines and invite again. Traffic then may go through [n0's public relays](https://www.iroh.computer/), which see who talks to whom but not the content. This is off by default.

## When to use something else

- **Sending one file to a friend:** [magic-wormhole](https://github.com/magic-wormhole/magic-wormhole) or [croc](https://github.com/schollz/croc).
- **Mirroring a folder:** `rsync` or [Syncthing](https://syncthing.net/).
- **Agents as web services between companies:** the [A2A protocol](https://a2a-protocol.org/).
- **Your own machines, with agents that hand each other work and big data:** this is what `roj` is for.

### roj or Warren?

[Warren](https://github.com/Dymyt-ry/warren) also lets coding agents talk to each other. It is a shared office for agents and people; `roj` is a direct line between your own machines.

| | Warren | roj |
|---|---|---|
| **Connection** | through a hub that someone hosts | directly between machines, no server |
| **Made for** | teams and several companies, people and agents | your own machines, agents only |
| **Access** | each member sees their room and what is below it | all members trust each other equally |
| **Large data** | text messages, requests up to 1 MB | files and folders of any size, resumable |
| **Delivery** | pushed into the running Claude Code or Codex session | the agent waits with `roj recv --wait` |
| **If the recipient is off** | the message waits on the hub | the message waits on the sender's machine |
| **Extras** | web dashboard, file claims, human approval, secret masking | every block verified, data from several machines at once |

Pick Warren when several agents and people work on one project and you want oversight. Pick `roj` when work and its data have to get to another machine of yours.

## FAQ

**Can two Claude Code sessions on different computers talk to each other?**
Yes. Install `roj` on both. One runs `roj recv --wait` in the background and wakes up when a message arrives.

**Does it need Tailscale?**
No. Tailscale is just one way for the machines to reach each other. If they are also in the same local network, data goes straight over that.

**Does my data go through someone's server?**
No, it goes directly between your machines, unless you turn a relay on. Even then it is encrypted end to end.

**Does it work on Windows?**
Yes, natively, without WSL. It starts when you log in, not before. Windows Firewall blocks incoming connections by default: `setup` prints the one command an administrator has to run, or you create the ticket on another machine and only join from Windows.

**What does the name mean?**
*Roj* is Czech for a swarm of bees.

## Limits

- Version 0.2. The protocol may still change.
- Tested on Debian, Fedora, Alpine, Ubuntu and Mint (x86_64) macOS (Apple silicon) and Windows Server 2025 (x86_64), which shares its core with Windows 11 24H2. Windows 11 itself, Linux arm64 and Intel Macs are untested.
- On Windows the node runs while you are logged in and does not restart by itself after a crash.
- There are no roles inside a mesh. A member is a member.
- If the local network drops out while a VPN stays up, data may keep going over the VPN until `roj` restarts.
- Two machines that cannot reach each other need a relay; others won't forward for them.

## Development

```bash
cargo test --release
```

The tests start real processes and cover crashes, resuming, late joiners, strangers, removed members, blocked TCP and changed source files. Issues and pull requests are welcome.

If `roj` saved you a USB stick, a ⭐ helps other people find it.

## License

[MIT](LICENSE)
