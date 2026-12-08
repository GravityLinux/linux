Experimental M4 Max internal-panel HDR
=====================================

Scope
-----

The T6041/J616c internal mini-LED panel on macOS 26.6-compatible DCP
firmware exposes the standard DRM ``HDR_OUTPUT_METADATA`` and ``Colorspace``
properties. HDR uses type-1 metadata, SMPTE ST 2084 (PQ) and BT.2020 RGB.
``appledrm.hdr=0`` disables this experimental capability. Other SoCs and
external connectors retain their existing behavior.

The connector describes the compositor's primary RGB image. 8-bit RGB is
accepted during HDR transitions, since compositors may test the old image
before allocating their HDR composition buffers. 10-bit and FP16 RGB
scanout are supported. YUV and overlay planes are rejected while HDR is
active, allowing compositors to fall back to composition. HLG, HDR10+ and
Dolby Vision are not separate supported hardware output encodings; a
compositor can convert source content to the supported PQ output.

Internal DCP firmware supplies no EDID and advertises only an SDR link
color mode. A synthesized EDID/DisplayID describes the panel's P3/D65
primaries and PQ/BT.2020 input capability. Its timing preserves the exact
firmware clock and notch-adjusted coordinates; DRM modes still come
exclusively from firmware. This descriptor is a standard panel profile,
not a recovered factory ICC calibration. The 1600-nit peak matches the
J616c ADT's LmaxProduct and EDRPotentialHeadroom; 1000-nit full-frame
luminance comes from Apple's 2024 XDR specification, support.apple.com/121554.
CTA quantization represents the latter as approximately 993.5 nits. Black
level is unknown. Neither optical luminance nor color accuracy was measured.

Userspace dependency
--------------------

libdisplay-info 0.3 does not derive high-level HDR capabilities from the
embedded CTA block in DisplayID 2.0. Automatic KWin detection requires a
library with these upstream fixes, or the corresponding backports:

* 788c056: DisplayID 2.0 data-block support.
* d535192: share CTA parsing context.
* 34b3635: allow absent CTA extension flags.
* 4713505: expose internal CTA parse/destruction helpers.
* 7324cca: parse CTA data embedded in DisplayID.
* 73ec53d: derive HDR/color capabilities from the embedded data.

Qualification used an isolated ABI-compatible 0.3 backport build, without
replacing the system library or forcing KWin to assume HDR support. The
backport's 65 tests passed, including the actual panel descriptor and
truncated/malformed nested-block regression tests. Do not substitute a
different libdisplay-info SONAME by symlinking it.

Firmware evidence and atomic state
----------------------------------

An instrumented macOS GUI boot submitted an extended-linear Display P3
RGBA16Float CAMetalLayer workload and reported EDR headroom from 1 to 16.
The reference showed physical brightness and reciprocal pixel gain
changing together. No gain-map-creation RPC was observed.

For T6041 firmware 26.6, the recovered swap fields are:

=================== ============
Field               Byte offset
=================== ============
brightness update   0x354
brightness flags    0x358
physical nits       0x35e
luminance limit     0x376
pixel scale         0x37e
inverse pixel scale 0x3e6
=================== ============

Compile-time assertions preserve these offsets, the 0x588-byte swap and
the 0x22c-byte surface. The gains are encoded as binary64 using integer
arithmetic; 11,604 comparisons against independent IEEE-754 conversion
passed. The named fields replace padding without moving other profiles.
Gain programming is restricted to the qualified internal panel.

Connector validation never sends firmware RPCs. A metadata-only change
includes affected planes; a plane-only flip inherits the connector color
state. PQ RGB uses transfer 16 and primaries 9. Returning to SDR resets
the gains and restores the requested SDR backlight level.

Hardware probes
---------------

Run with the normal compositor stopped. The KMS probe intentionally
disables the display when finished; restart the compositor afterward::

    cc -O2 -Wall -Wextra $(pkg-config --cflags libdrm) dcp-hdr-test.c \
        -o dcp-hdr-test $(pkg-config --libs libdrm) -lm
    sudo ./dcp-hdr-test --test-only
    sudo ./dcp-hdr-test

The full probe checks PQ, malformed metadata, unsupported HLG, the 8-bit
transition, real 10-bit and FP16 commits, plane-only and metadata-only
updates, SDR restoration and disable. The TEST_ONLY subset also ran with
``dcp:iomfb_swap_submit`` tracing enabled: it produced no hardware swaps.
All 13 full-sequence checks passed on the final development kernel.
``edid-decode --check`` passed on its actual exported descriptor; it warns
about the legacy 1.2 base container and missing sRGB interoperability bit.

The native Wayland probe requires wayland-devel, wayland-protocols-devel
and libdrm development files. Generate the protocol sources with
``build-wayland-hdr.sh``, then run ``./wayland-hdr`` under an HDR-capable
compositor. It exports three ARGB2101010 DMA-BUFs, declares BT.2020/PQ via
``wp_color_manager_v1``, honors buffer release and CPU synchronization,
and animates small highlights on a dark background. It uses no audio.

M4 Max qualification on 2026-11-13 used KWin 6.8.2 with the compatible
libdisplay-info backport, normal hardware GPU composition and DCP scanout.
The native PQ client completed 180-frame runs, and debugfs confirmed
KWin's imported AR30 composition buffer attached to the display device.
With VRR enabled, the actual DCP submission trace had a median interval
of 8.335 ms (119.98 Hz). HDR/SDR/HDR transitions and backlight updates
completed without GPU or DCP errors. With KWin's VRR policy set to Never,
the measured rate was 60 Hz in both HDR and SDR. A 120-Hz mode alone is
not evidence of 120 presented frames per second.

Remaining qualification
-----------------------

HDMI and USB-C HDR are disabled. They additionally require qualified
external link-color selection and HDR metadata transmission to the sink;
panel gain programming must not be reused for those links. An HDR sink
and a macOS reference capture are needed before enabling them.

MPV/libplacebo rendering the native PQ PNG reproduces an independent
compute timeout in this GPU kernel baseline, with HDR both enabled and
disabled. The native 10-bit DMA-BUF probe avoids that compute path and
passes. This is an outstanding GPU issue, not a successful MPV playback
qualification. Optical color accuracy, peak/full-frame luminance and
long-running thermal behavior also remain unmeasured.
