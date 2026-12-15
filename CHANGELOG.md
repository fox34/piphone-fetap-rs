# Changelog

## 1.4.13

Dependencies:

- `rvoip` and `rvoip-sip-dialog` 0.3.12 → 0.5.10, `rand` 0.9 → 0.10.
- Minimum Rust version 1.91 → 1.95, which rvoip 0.5 requires.

## 1.4.12

Fixes:

- Incoming calls behind a NAT. rvoip rewrote only the Contact of the REGISTER
  to the address the registrar saw (`received`/`rport`); the Contact of a call
  kept the private address, so the provider's ACK never arrived. The session
  now learns that address from the REGISTER response and restarts once with it
  (once no call is up or ringing), which also fixes the address in the SDP and
  the Contact of outgoing INVITEs.
- Hanging up always ends the call locally, even if rvoip still waits for the
  ACK of an answered call. The BYE is sent in the background, and rvoip's own
  late end event for that call no longer produces a second end event.

## 1.4.11

Fixes:

- Optional outbound proxy (`[sip] proxy`). A provider whose registrar name
  spreads over many equal nodes answered each INVITE authentication retry
  from a different node with `stale=true`; routing through its proxy keeps
  REGISTER and INVITE on one server. The proxy name is resolved once at SIP
  start to an address of the endpoint's IP family, since rvoip would otherwise
  pick its IPv6 address and fail to send from the IPv4 socket.

## 1.4.8

Fixes:

- Decode percent-encoded SIP caller numbers before whitelist and ringtone lookup.

## 1.4.7

Development:

- Dev container (`.devcontainer/`) with Rust, Node.js and the ALSA/libgpiod headers.

## 1.4.5

Features:

- The green status LED blinks while an incoming call rings.

## 1.4.4

Fixes:

- Restore the busy tone after remote hangup.

## 1.4.3

Fixes:

- A sound card that loses its place during a call is put back to work instead of
  silencing the conversation until it ends.
- The status page no longer reports two unused fields: `hungup` and the
  configuration file's `mtime`.

## 1.4.2

Fixes:

- A failed GPIO read is retried instead of leaving the dial and the hook switch
  silently dead.
- Declining an incoming call no longer takes an ongoing call down with it.
- A panic in an audio thread no longer deadlocks everyone waiting for the sound
  card.
- Two threads stopping the same sound now both wait for the card to be free.
- Dialling a feature no longer blocks the hook switch while a tone plays.
- A `systemctl` that fails no longer exits the phone in the middle of a call.
- Starting the LED dimming thread no longer takes the phone down if the thread
  cannot be created.

Changes:

- Commands are dispatched in one place, so the dial and the web interface can no
  longer drift apart.
- Added `rustfmt.toml` (`max_width = 120`).

## 1.4.1

Initial release.
