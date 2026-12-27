# Spare Room

Lend a measured, sandboxed part of a Windows PC to someone you trust. They get a real virtual machine, for example Arch Linux, with the processor, memory, storage space and graphics card you allow. You see what it uses, and you can stop it at any time.

There are two programs:

| Program | Who runs it | What it does |
| --- | --- | --- |
| `spare-room-lend` | The person lending their PC | Dashboard window and tray icon. Sets and enforces every limit, runs the machine in the sandbox |
| `spare-room-use` | The person using it | Keeps the machine's disk, gives the machine its internet, opens its screen and terminal |

**Status: first working version, for trying out between two PCs you own.** It is not signed, has no installer, has not been reviewed by anyone else, and has so far only been tested with both halves on one PC. Use it only with the clear consent of the PC's owner. See [What is not done](#what-is-not-done).

## Use it

Both PCs need the same version of Spare Room. The lender's PC needs the Windows feature **Windows Hypervisor Platform** ("Turn Windows features on or off"). Both programs are native windows (egui). Closing a window leaves the icon beside the clock, where **Quit** ends the program. Starting a program again shows the window of the one that is running.

1. Borrower: start `spare-room-use`, choose **Invite a lender**, and send the invite to the lender over a channel you trust. It works once, for 15 minutes.
2. Lender: start `spare-room-lend`, paste the invite, choose **Pair**. Both windows show the same six-digit check number.
3. Lender: set the limits and switch **Sharing** on. It is off until you do.
4. Borrower: choose **Arch Linux, ready to use**, or install any system from an `.iso`. Then **Start the machine**, and open its screen or terminal.
5. Borrower: when you stop for a while, **Pause** the machine. It is back in seconds, just as you left it, and you may close your program meanwhile. **Shut down** gives the lender's memory back.

By default the two PCs only find each other on the same network or a VPN. Switch on **Over the internet** in both; it works at once, without a restart, but see [Far apart](#far-apart). It uses iroh's public relay servers, which cannot read the traffic but do see both internet addresses.

Both programs keep a log (**Show the log file**): the connection, each start and how long it took, errors. Never an invite, a key, or what goes through the machine. The lender can choose to show theirs to the borrower, to find problems together; that is off by default.

`spare-room-lend --uninstall` removes its settings and the sandbox profile.

## What the lender controls

| Limit | How it is kept |
| --- | --- |
| Processor | Hard limit by Windows (job object), changes at once. The machine also runs below normal priority |
| Cores, memory | Fixed size of the machine; Windows ends it if the engine goes over. Changes at the next start |
| Storage | Size of an encrypted working copy. It is deleted when the machine stops, unless the lender allows it to be kept |
| Paused machines | How long one may stay in this PC's memory, from 30 minutes to 3 days. After that it is shut down, or, if the borrower is not connected, switched off like pulling the plug |
| Network speed | Each direction, for everything sent between the two PCs |
| Graphics card | Off by default. The owner's programs go first. The percentage is approximate: Windows offers no true limit, so the machine is paused for moments. Memory on the card is shown but cannot be limited |
| Credits | Every core hour, GB of memory, GB of network and graphics hour has a price. At zero the machine shuts down |
| Time | Between set hours, or only while the owner is away |

## Why it is safe for the lender

- The engine (QEMU) runs in an **AppContainer**, the sandbox Windows uses for Store apps. It has one permission: the hypervisor. It cannot open the owner's files or use the network.
- The machine's network cable leads only to the borrower's PC. It cannot see the lender's network, and what it does online comes from the borrower's address.
- It gets no shared folders, clipboard, sound, or USB devices from the lender's PC. The engine is on a separate, invisible desktop.
- If the lender's program ends for any reason, Windows ends the machine with it.
- The borrower can only ask to start, pause, stop and see the machine. A paused one keeps its memory until the time set for that is over. Every rule is stored and checked on the lender's PC.

No sandbox is perfect. A flaw in QEMU **and** in Windows together could still let a machine out, so lend only to people you trust and keep Windows up to date.

**The borrower is not protected from the lender.** Whoever owns a PC can read the memory of a machine running on it. Do not keep passwords or private keys in the machine.

## Where the disk is

The disk is a file on the borrower's PC. The lender's PC fetches blocks when the machine needs them and sends changes back in the background. When the system inside asks for its data to be safe, the answer waits until everything has arrived and is safely stored, so a cut connection, or a power cut at either side, does not damage the disk.

Two things make up for a slow line:

- **Fetching ahead.** The lender's PC reports which blocks a start needed, and the next start has them sent at once. While the system reads in order, the following blocks are sent early too, and otherwise, on a quick line with nothing better to do, those around it. How many are on their way at once follows what the line carries, so that they form no queue. Blocks that something is waiting for go first, then the network and the screen, then changes on their way home.
- **Keeping the copy**, if the lender switches it on. The borrower holds its key and sends it with each start, so the lender cannot read the copy while the machine is off. A kept copy is used only if the last run ended cleanly, no other run has used the disk since, its index opens with the borrower's key, and each block matches its checksum. Otherwise it starts empty. Pairing with someone else, or switching this off, deletes it.

## Far apart

What matters between two distant homes, in this order:

1. **Avoid the public relays.** They pass on only about 50 KB a second. The room shows whether it is connected directly or through a relay, and how long a round trip takes.
   - **Open a port at the borrower.** In the borrower's router, forward UDP port 47800 to their PC. This needs a public IPv4 address of their own, and a lender whose line can send IPv4. Most lines with IPv6 can.
   - **Or run a relay of your own**, on a small server with a name and both IPv4 and IPv6. Install it with `cargo install iroh-relay --features server`, give it a certificate (it can get one itself), and open TCP 80 and 443 and UDP 7842. Enter its address under **Make the connection faster**. Without further settings anyone may use such a relay. Allow only the IDs of the two PCs: both programs have a button that copies them, and a new lender's ID must be allowed before the pairing. If the relay does not answer, the public ones are used until it does.
2. **Keep the copy** at the lender, so that a start fetches almost nothing. Only the very first start of a new disk is slow, about five minutes.
3. **Pause** instead of shutting down.

The distance itself remains: for example about 180 ms for a round trip between two continents, on every key press. [An idea for later](docs/idea-server-near-the-lender.md) is a small server near the lender that holds the disk.

## What was measured

Measured on one PC on 2026-12-27 (Windows 11 Home, GTX 1650), with real Arch Linux inside. The times are from a PC that was also busy with other things:

| Check | Result |
| --- | --- |
| Reach the home network, router, this PC, VPN addresses from inside | All closed; the same addresses were open from Windows |
| Engine's own network connections | None |
| Processor limit 30% and 10%, three cores fully busy | 32% and 11%, measured by Windows |
| 1.3 GB written and read back with 1 GB of storage lent | Identical; the copy stayed at 1.00 GB |
| Network limit 20 Mbps | 17 to 20 Mbps |
| 97,000 random disk operations with 230 cut connections | Every byte right |
| Credits at zero | Clean shutdown, no new start |
| Lender's program killed | The machine ended with it |
| Borrower's program gone for 36 s | The machine waited and went on, no disk errors |
| 3D test on the lent card | 60 fps; a 20% limit gave about 21% on average |
| The two programs 175 ms apart for everything, 20 Mbps, simulated: the very first start of a new Arch disk | 311 s and 272 MB. The machine waited for some 2,700 blocks, most of them one after the other. Once per disk |
| The same, later starts with a kept copy | 31 to 37 s, at most 1 MB; the PC was about 70% busy with other things |
| The same, a start without a kept copy, once it had learned what a start needs | 85 s, 174 MB |
| The same, saving 20 small files, each made safe before the next | 12 to 17 s |
| The same, moving text on the machine's screen | 21 pictures a second |
| Paused, the borrower's program closed and opened again, continued | Reachable after 1 to 2 s, the same run |
| The borrower's own relay stopped, and started again later | Connected through a public one after 7 s; back on the own one about a minute after its return |
| A kept copy after a crash, a disk used elsewhere, damaged blocks, another key | Never gave old or wrong data |
| Restart from inside the machine, then pulling the plug | Files written after the restart were intact |

`tests/by-hand` holds the scripts behind this table. They drive development builds.

## Build

Needs Rust and an unpacked MSYS2 QEMU for Windows.

```
python tools/make-engine.py PATH/TO/ucrt64
python tools/make-licences.py PATH/TO/ucrt64 FOLDER/WITH/THE/PACKAGES
cargo build --release
python tools/make-folders.py
cargo test
```

## Licence

MIT, see [LICENSE](LICENSE).

QEMU is not part of this repository. It is a separate program under the GPL version 2. `tools/make-licences.py` collects its licence texts and those of all libraries, with the address of each source, in `engine/licences`; they have to go along when you pass the programs on. Everything else is Rust; there is no web server and no browser part.

## What is not done

- Installer, code signature, automatic updates, start with Windows.
- A test between two homes over the internet, and with an AMD or Intel graphics card.
- The clock inside the machine after a long pause, and a lender's PC that goes to sleep while a machine is on: neither is handled.
- [A small server near the lender](docs/idea-server-near-the-lender.md) for the disk and the internet exit, when the two PCs are far apart: an idea to explore.
- Installing Windows inside the machine.
- More than one machine per lender.
- Keyboards other than US on the machine's screen: keys go by their place, so set the layout inside the machine.
- Showing 3D in the screen window at full speed. A desktop inside should use a remote desktop of its own, such as `wayvnc` over SSH.
- Opening a room from InfraWerf. The machine's SSH is on `127.0.0.1`, so InfraWerf can already be pointed at it.
