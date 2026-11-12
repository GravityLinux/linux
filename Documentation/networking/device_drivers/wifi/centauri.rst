.. SPDX-License-Identifier: GPL-2.0-only

Apple Centauri (N1)
==================

Radio capabilities
------------------

Before registering the wiphy, the driver queries the firmware's initial
parameters and channel list. Legacy rates, HT MCS masks, VHT MCS maps and
HE capabilities come from the returned IEEE information elements. They are
not inferred from the PCI identity or retained from a reference boot.
HE is limited to station operation. Capability formats with unimplemented
variable-length PPE thresholds are not advertised as HE.

The initial implementation accepts plain 20 MHz channel entries in the
2.4 and 5 GHz bands. Entries containing undecoded channel metadata or wider
channel combinations are omitted. This excludes DFS channels and 6 GHz from
the initial channel table. Regulatory transmission controls remain separate
from the capability description; channels initially carry NO_IR.

Linux's ``00`` regulatory request selects the firmware's observed ``XZ/0``
cold world profile. Country-specific requests retain the observed profile
value 1 when changing country. If the requested country is already active,
its existing third byte is preserved: firmware short-circuits same-country
updates without changing that byte. cfg80211 selects the country code, not
this unassigned firmware profile. A changed country must match the complete
three-byte readback; acknowledgment alone is insufficient. Host channel and TX-power restrictions remain separate controls.

Live station information
------------------------

Station signal comes from the peer-checked firmware link-status record.
Plain 20 MHz channel metadata is usable directly. For wider operation, the
returned IEEE beacon supplies the primary channel and contiguous width,
provided its BSSID and center match the live record. Interface information
can retain an earlier beacon across associations; mismatches remain
unavailable rather than becoming the current channel. The held association
BSS supplies HT capability when a plain live channel has no matching beacon.
Negotiated rate is not reported until its wire encoding is understood.

Scanning
--------

Scan requests accept up to four binary SSIDs, including a zero-length
wildcard. The driver constructs bounded SSID records rather than reusing
captured requests. Extra probe-request IEs and timing overrides are not
advertised.

Passive scans set the firmware passive flag explicitly. All-zero options
permit probe transmission and must not be used for passive requests.
Active and NO_IR channels use separate firmware requests under one cfg80211
scan. The NO_IR phase omits SSIDs and forces passive operation; either phase
can be cancelled. The initial restrictive channel policy can make an entire
SSID scan passive until host regulatory transmission controls are integrated.

The firmware's scan inhibit control terminates an active scan and prevents
new scans until released. Cancellation marks the host request aborted before
inhibiting scans, drains the firmware completion and its reported frames,
then releases the inhibit. Firmware can report status zero for this shortened
scan; that does not turn a requested cancellation into a successful host scan.

Transport errors or missing completions retain the generation fence and
request shared controller recovery. Teardown and unavailable transports retire
the host request without issuing further firmware commands.

Shared controller recovery
--------------------------

Centauri provides Wi-Fi and Bluetooth through PCI functions sharing one
physical controller and chip-enable line. The bootstrap function loads firmware
from the cold device identity; the runtime functions then register the Wi-Fi
interface, shared control service and Bluetooth HCI device.

Controller recovery removes all of these functions, including Bluetooth when
the fault originated in Wi-Fi. Existing Wi-Fi connections and Bluetooth links
are lost. After the controller is powered off and on, the driver verifies the
cold bootstrap identity before loading firmware and creating new DMA queues.
It does not reuse the previous runtime's queue pointers or firmware state.

Recovery is requested for firmware-management timeouts, invalid owned queue
state and transport failures. A failed regulatory update also requests recovery
when a connection or scan is in progress. Malformed received radio frames are
discarded locally and do not by themselves reset the controller.

Resetting one PCI function or asserting PCIe PERST alone does not restart the
shared firmware. The reset coordinator stops all function drivers before using
the PCI power-control provider to cycle the chip enable and reset the bus. The
same cold reset runs after all function drivers have been unregistered during
module removal. Loading the module again therefore starts from the bootstrap
identity rather than adopting an initialized controller.

DMA teardown disables bus mastering and drains outstanding transactions before
freeing coherent allocations. If a drain fails, those allocations are retained
instead of returning potentially device-accessible memory to the allocator.
Such a failure is reported in the kernel log and can require a platform reboot
to reclaim the retained memory. Cold-identity verification or permanent power
errors leave the controller offline; transient probe and resource contention
errors have a bounded retry.

MAC address changes
-------------------

The station address can be changed while the interface is down. Bringing the
interface up programs that address into firmware and verifies its readback
before accepting traffic. Multicast and all-zero addresses are rejected, as are
address changes while the interface is running.

Station counters
----------------

Station queries and dumps report connection time and host Ethernet packet and
byte counters for the current association. Counters start over on a successful
new association. Queries for another peer, and dumps while disconnected, report
no station.

These counters describe packets accepted by the transport and delivered to the
network stack. They do not report firmware retries, over-the-air acknowledgment
status, RSSI or negotiated PHY rates.

Multicast reception
-------------------

The asynchronous netdev receive-mode callback consumes the core's address-list
snapshots. A software filter in the Rust receive path accepts subscribed
Ethernet multicast addresses, with an all-multicast fallback for overflow,
IFF_ALLMULTI, IFF_PROMISC and resume until the next address snapshot.
Broadcast and unicast delivery are unaffected.
The snapshot is protected by the datapath lock and requires no firmware access
during endpoint sleep. No unassigned hardware filter command is programmed.

An access point can convert IP multicast into Ethernet unicast to the station.
Those frames follow ordinary unicast delivery, with IP membership filtering
performed by the networking core.

Station power saving
--------------------

The cfg80211 power-save control selects firmware-managed station sleep or
holds the station awake. Command 7 has a one-byte policy: bit 0 inhibits
automatic station sleep. Other policy bits remain clear. The command must
return an empty successful acknowledgment before the driver accepts a change.
The firmware chooses its sleep timing; explicit host timeouts are unsupported.

Power saving is enabled by default. The selected policy survives interface
stop/start and endpoint D3hot retention, and is reapplied after firmware
interface activation. Changing policy while inactive updates the saved value
without accessing a sleeping endpoint. This is separate from endpoint runtime
PM: an associated interface still holds its PCI runtime PM reference.

Endpoint power management
-------------------------

An open station interface holds a runtime PM reference. When the interface is
down, userspace can enable autosuspend through the PCI function's
``power/control`` attribute. The driver stops the firmware interface, drains
deferred work, disables its interrupts and stops bus mastering before the PCI
core enters D3hot. The firmware and coherent queues remain allocated.

Resume waits for the firmware's ready state and the driver's retained context
address before servicing queues. Regulatory requests received during system
sleep are deferred until that point. D3cold is disabled while the function is
bound, and retention requires the PCI NO_SOFT_RESET capability.

The system sleep callbacks additionally disconnect an active station and stop
NAPI. Resume restores the interface and NAPI; normal userspace connection
management can then reconnect. Wake-on-WLAN is not advertised. Hibernation is
rejected because it needs coordinated cold restoration of the shared
controller rather than retention of live queues.

Transmit buffer ownership
-------------------------

The transport allows up to 64 packets to remain outstanding in separate DMA
buffers. Advancing the firmware's submission consumer does not release these
buffers. Transmit completions contain an inclusive final cookie and a packet
count, allowing one completion to retire a batch of consecutive packets.
Every cookie in a batch must match a currently owned buffer before any buffer
is released. This check also covers submission-ring wraparound.
