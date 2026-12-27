# mdrab

mdrab sends sound from one computer to another, where it shows up as a
microphone. Both computers run the same program: one sends, the other
receives. On Linux, mdrab creates that microphone itself. On macOS it plays
into a loopback driver instead: a virtual audio device that is both an
output and an input, so other programs record from the driver.

```
 sending computer                            receiving computer
┌──────────────────────────────┐            ┌────────────────────────────────┐
│ a program's output,          │            │                                │
│ a loopback driver or a mic   │    UDP     │ mdrab ─▶ a microphone ────────┼─▶ Discord, OBS,
│          └─▶ mdrab ──────────┼───────────▶│                                │   games, browsers
└──────────────────────────────┘            └────────────────────────────────┘
```

Audio travels as 48 kHz stereo, uncompressed, in packets holding 2.7 ms of
audio. Devices and programs running at other rates, or in mono, are
converted.

## Requirements

- macOS, or Linux with PipeWire 1.2 or newer. PipeWire is the software that
  handles sound on most Linux systems; `pipewire --version` says which one a
  machine has. Windows isn't supported.
- On macOS, a loopback driver such as
  [BlackHole 2ch](https://github.com/ExistentialAudio/BlackHole), which is
  free: `brew install --cask blackhole-2ch`. macOS gives a program no way to
  create an audio device of its own, so mdrab needs the driver for both jobs:
  to send another program's output, and to appear as a microphone when
  receiving. Until the Mac's audio service has been restarted
  (`sudo killall coreaudiod`) or the machine rebooted, macOS doesn't list the
  new device, so neither does mdrab.
- Rust 1.96 or newer to build. [rustup](https://rustup.rs) is the simplest
  way to get it; a distribution's own package may be older. On macOS the
  build also needs the Xcode Command Line Tools (`xcode-select --install`).
  On Linux it needs PipeWire's headers: `pipewire-devel` on Fedora,
  `libpipewire-0.3-dev` on Debian and Ubuntu.

## Build

In the project folder:

```
cargo build --release
```

That puts the program at `target/release/mdrab`. On macOS, don't run that
file. Build the app bundle instead:

```
packaging/macos/make_app.sh
```

It does the same build and wraps the result in `target/release/mdrab.app`.
Run the bundle, for example with `open target/release/mdrab.app`, because
macOS ties the microphone permission prompt to an app. A bare binary started
from a terminal makes the terminal ask, and the permission then goes to the
terminal rather than to mdrab.

On Linux, copy the binary somewhere on your path, `~/.local/bin` say, and
`packaging/linux/mdrab.desktop` into `~/.local/share/applications` if you want
it in your applications menu.

## The window

Both computers show the same window. Tick what this computer should do,
fill in its settings and press **Start**. Both boxes can be ticked at once,
so one computer can send and receive. While it's running only **Buffer**
can be changed; press **Stop** first to change anything else. Closing the
window stops everything and ends the program. There is no command-line mode;
mdrab is its window.

**Nearby computers** finds the other machine for you: press **Scan** and
every computer on your network with an mdrab window open answers with its
name, its address and what it is set to do. Click one to fill in **To** and
**Port** on this computer. A machine on two networks — Wi-Fi and an
Ethernet cable, say — answers once per address, so the list lets you pick
the path. The
search uses UDP port 5005, and firewalls have to let it through; the
commands are under Receiving computer.

While running, a status area under the buttons reports on sending and on
receiving. For sending, it counts the packets sent so far and shows how loud
the audio is. For receiving, it shows the address packets come from, how full
the buffer is, and the drift, lost and underrun figures explained under
Latency.

## Sending computer

1. Open mdrab and tick **Send audio from this computer**.
2. Pick the **Device** to capture from. To send another program's output,
   pick whatever that program plays to. On macOS that is the loopback
   driver: set the program's output device to it in the program's own audio
   settings. A digital audio workstation such as FL Studio has such a
   setting; most other programs play to the Mac's output device as a whole,
   which the Sound pane of System Settings picks. Pointing the Mac's whole
   output at the loopback driver means the Mac's own speakers stop hearing
   it; to hear it as well, make a Multi-Output Device in Audio MIDI Setup
   that contains the driver and your speakers, and set that as the output.
   On Linux, pick the speakers or headphones the program plays to. mdrab
   lists them as inputs as well as outputs, because what plays out of a
   device can be recorded.
3. Under **To**, enter the receiving computer's address in the address box —
   or press **Scan** under Nearby computers and click the receiving one in
   the list, which fills it in. The number box beside it is the **Port**;
   leave it at 5004 unless something else on the receiving computer uses it.
4. Press **Start**. macOS asks once for permission to record.

The receiving computer's address is the one it has on your network. On
Linux, `ip -4 addr` lists its addresses, as does the Network panel in the
settings. On macOS, `ifconfig` lists them, and `ipconfig getifaddr en0`
gives the Wi-Fi one on a laptop. The Sharing pane of System Settings shows
the computer's name too. It ends in `.local`.

Either an address or a name can go under **To**, as long as the sending
computer can turn the name into an address. macOS and Fedora Workstation
resolve `.local` names without any setup. Elsewhere, use the address.

## Receiving computer

1. Open mdrab and tick **Receive audio as a microphone on this computer**.
2. **Output** says where the received audio goes.
   - On Linux, leave **Output** on `"mdrab" (virtual microphone)`. That
     choice makes mdrab create a microphone called "mdrab", which other
     programs can record from.
   - On macOS, pick the loopback driver. mdrab plays the audio into the
     driver, and other programs record from it.
3. **Port** must be the same number the sending computer sends to, 5004
   unless you changed it there. The **To** address is for sending only, so a
   computer that just receives leaves it empty.
4. Leave the **Buffer** slider where it is for now (see Latency) and press
   **Start**.

In Discord, OBS or a game, choose "mdrab" as the microphone. On macOS,
choose the loopback driver.

Firewalls have to let UDP in on two ports. **5004** is needed on the
receiving computer, where the audio arrives. **5005** is needed on every
computer that should appear in a Scan, because an open window answers
scans whether it is busy or not. Fedora blocks both by default:

```
sudo firewall-cmd --add-port=5004/udp --permanent
sudo firewall-cmd --add-port=5005/udp --permanent
sudo firewall-cmd --reload
```

Ubuntu ships its `ufw` firewall switched off, so out of the box nothing
there needs changing; if you switched it on, allow the same two ports,
`sudo ufw allow 5004/udp` and `sudo ufw allow 5005/udp`.

On macOS the firewall is off unless you switched it on (System Settings,
Network, Firewall). If it is on, allow mdrab when it asks, or add it to
the firewall's list of allowed programs.

There is no password. Any computer that can reach the port can send audio
to it, and the status area shows the address the packets came from. A
receiver follows one sender at a time, so two sending at once interfere. On
a home network that's fine; don't open the port on a network you don't
trust.

## Latency

Audio can't be played until a little of it has arrived, and the **Buffer**
setting, in milliseconds, is how much: the program keeps that much in hand
before playing. A cable between the computers works with 5–10 ms. Wi-Fi
needs 20–30 ms because packets arrive unevenly. The slider can be moved
while running, so start low. There is a floor under it, described below.

What you hear lags the source by the buffer, plus whatever the program
recording from the microphone adds on its own.

On the receiving side, the status area shows:

- **drift**: how much faster or slower this computer's audio clock runs
  than the sender's, in parts per million. The receiver resamples by that
  much to stay in step, so anything under a few hundred is normal.
- **lost**: packets that never arrived. Each one leaves a silent gap as
  long as the packet, 2.7 ms.
- **underruns**: times the device asked for data that hadn't arrived yet.
  Playback stops for a moment each time, until the buffer has refilled.
  Raise the buffer if this number grows.

There is a floor under the buffer: the audio device hands over sound in
blocks, and a whole block has to be ready before any of it plays. The
status area shows the size ("device block 512 (10.7 ms)"). On macOS, mdrab
takes whatever block size the device, or a program sharing it, has set. On
Linux, mdrab asks PipeWire for 128 frames, which is 2.7 ms, but PipeWire
runs every program in step with one block size and won't go below a minimum
of its own, which is 1024 frames (21 ms) by default. To lower that minimum,
run `mkdir -p ~/.config/pipewire/pipewire.conf.d`, save this there as
`20-low-latency.conf`:

```
context.properties = {
    default.clock.min-quantum = 128
}
```

Then restart PipeWire:

```
systemctl --user restart pipewire pipewire-pulse wireplumber
```

## Two computers joined by a cable

A direct Ethernet cable between two computers gives the steadiest link, with
less delay than going through a router. A computer without an Ethernet socket
needs an adapter or a dock for it. Nothing on a direct cable hands out
addresses, so give both ends static ones in each computer's network settings,
in a range nothing else uses, for example `10.77.0.1` and `10.77.0.2` with
mask `255.255.255.0`, and leave the gateway field blank. That keeps each
computer's route to the internet on its other connection, if it has one.
Enter the far end's cable address under **To**.

If both computers are also on the same Wi-Fi, you can switch between the
two paths by changing the address: the cable address goes over the cable,
the Wi-Fi address over Wi-Fi. A `.local` name resolves to whichever of the
two addresses the sending computer finds first, so it can take either path;
use addresses to choose.

## Settings

Choices are saved whenever they change, in `settings.conf`:

- macOS: `~/Library/Application Support/mdrab/settings.conf`
- Linux: `~/.config/mdrab/settings.conf`

It's a plain `key = value` file and can be edited by hand, with mdrab
closed: the file is read when mdrab starts and written whenever a choice
changes. Delete it to start over.

## For developers

```
cargo test                      # logic: packet format, resampler, receive buffer
cargo test -- --ignored         # also the tests that use real audio devices
cargo clippy --all-targets
```

Plain `cargo test` leaves out the tests that use real audio devices, since
those need hardware; the second line adds them. They need a loopback driver
and, on macOS, microphone permission for whatever runs them. They play
silence or a test signal into the loopback driver and read it back, so they
make no sound.

`src/jitter.rs` has the part worth reading first: the receive buffer that
places packets by timestamp and nudges its consumption rate to absorb the
clock difference between two machines. Its tests run a fake sender and a fake
audio device for simulated minutes at a time.

## Troubleshooting

**The system is asking whether mdrab may use audio input.** macOS shows that
prompt the first time mdrab tries to record, and mdrab can't open the device
until it has been answered, so that first Start ends there. Answer **Allow**,
then press Start again. If the prompt was dismissed, allow mdrab in the
Microphone list under Privacy & Security in System Settings.

**Nothing arrives.** Press **Scan** on the sending computer. If the
receiving one appears in the list, the network path works and the settings
are what's wrong: check that **Port** is the same on both computers and
that the address under **To** is the receiving computer's. If it doesn't
appear, the usual suspects are its window not being open, or UDP 5005
being blocked on the machine that should have been found — the commands
are under Receiving computer. Some Wi-Fi networks keep their devices from
talking to each other at all (guest and café networks often); on those,
neither Scan nor audio can work. When audio still doesn't arrive, 5004 is
the suspect, and the status area on the receiving computer shows the
address that packets last came from, or "nothing yet".

**The build fails on macOS with `error: unknown architecture`, naming
`arm64e.x1-macos`.** The Command Line Tools contain an SDK newer than their
linker, and that SDK describes the system libraries in a form the linker
can't read. `pkgutil --pkg-info=com.apple.pkg.CLTools_Executables`
gives the tools' version, such as 26.6. Pick the newest SDK in
`/Library/Developer/CommandLineTools/SDKs/` that is not newer than it
(`MacOSX26.5.sdk`, not `MacOSX27.0.sdk`), and point the build at it:

```
export SDKROOT=/Library/Developer/CommandLineTools/SDKs/MacOSX26.5.sdk
```

It has to be set whenever you build. `make_app.sh` runs a build too, so set
it before that as well.

## License

Apache-2.0
