# Research: capture routes across Linux (21 Nov 2026)

Desk research by a research agent. **[P]** means a primary source (release notes, bug tracker or README); **[S]** means speculative or uncited. Nothing here has been tested on hardware other than the Hyprland and NVIDIA machine.

## Portal ScreenCast by desktop

| Desktop | DMA-BUF and modifiers (NVIDIA) | Window capture | Restore token | Known game-recording bugs |
| --- | --- | --- | --- | --- |
| GNOME (mutter 48–51) | Explicit modifiers since mutter !3537, which enabled NVIDIA DMA-BUF screencast **[P]**. The NVIDIA remote-desktop path regressed (#3297) **[P]**. | yes | `persist_mode=2` restores with no dialog **[P]** | Black tearing with NVIDIA 555 **[P]** |
| KDE (KWin 6.4–6.6) | Negotiated **[P]** | yes | Supported, but persistence bugs recur (#480235, #492251) **[P]** | Metadata cursor stutter in 6.5.x, fixed in 6.6 (#513749). HDR is converted to 8-bit sRGB **[P]** |
| wlroots (xdpw 0.8.x) | Implicit and explicit modifiers since 0.8.0 **[P]** | Since 0.8.0 via ext-image-copy-capture, needs Sway 1.11+ **[P]** | Since 0.7.0, persist mode set by an environment variable **[P]** | 0.8.3 stalls recordings. 0.8.4 fixed freezes when buffers run out **[P]** |
| Hyprland (xdph 1.5) | All DMA-BUF planes since 1.5.0. SHM fallback since 1.3.12 **[P]** | window, region and workspace **[P]** | Only if "allow restore token" is ticked. `allow_token_by_default` is off by default **[P]** | Out-of-buffers freeze fixed in 1.5.0 **[P]** |
| COSMIC | ext-image-copy-capture **[P]**. NVIDIA DMA-BUF unverified | yes **[S]** | not confirmed | Black frames and offset window captures **[P]** |
| Gamescope (Steam Deck) | No portal of its own. Publishes a PipeWire node `gamescope` **[P]** | game only | no prompt **[S]** | — |

Tokens are single-use, so the new token from every Start must be stored. No portal can grant capture without the user the first time.

## Routes that don't use the portal

- **X11:** XComposite for windows, XShm for screens. OBS uses these plus obs-vkcapture. NvFBC is disabled on GeForce unless patched **[P]**. GSR uses NvFBC on X11.
- **KMS plane grab:** a setcap'd helper like `gsr-kms-server`. Impossible in Flatpak without pkexec, polkit and a host proxy **[P]**. Security cost: any user-reachable binary with CAP_SYS_ADMIN can read every screen.
- **Vulkan layer capture** (technique only: obs-vkcapture is GPLv2, so clean-room):
  - Hook `vkQueuePresentKHR` and blit the image to an exportable DMA-BUF ring.
  - Send the fds over SCM_RIGHTS and signal completion with a sync_file.
  - This gives exact game frames, no compositor cost, VRR-correct timestamps and access to HDR swapchains.
  - One layer covers Proton (DXVK and VKD3D are both Vulkan). Native GL games need an EGL/GLX interposer.
  - No vendor statement on anti-cheat. MangoHud and vkBasalt work under EAC and BattlEye in practice **[S]**.
  - Overhead is unpublished, so it must be measured.
- **Gamescope node:** connect to the node with `media.name=gamescope` **[P]**.
- **ext-image-copy-capture-v1 used directly:** wlroots, COSMIC, Mir and jay implement it **[P]**. Hyprland and niri have it planned. KWin won't implement it (December 2025) **[P]**.

## Picking the route at runtime

- **Sandbox:** `/.flatpak-info` or `FLATPAK_ID`.
- **Session type:** `XDG_SESSION_TYPE`, `WAYLAND_DISPLAY`, `DISPLAY`.
- **Gamescope:** `XDG_CURRENT_DESKTOP=gamescope`.
- **Wayland globals:** the registry, for the capture protocols.
- **Portal properties:** `version`, `AvailableSourceTypes`, `AvailableCursorModes`, plus a quirks table keyed by backend version.
- **GPU vendor:** `/sys/class/drm/card*/device/vendor`.
- **Degraded stream:** treat an SHM negotiation as degraded.
- **Layer handshake:** if the game's layer connects within about 2 s, use it.

## Recommended build order

1. Harden the portal path: token rotation, a quirks table, SHM detection, and test VMs for GNOME, KDE, sway and COSMIC.
2. Gamescope node source.
3. Moment's own Vulkan capture layer: the main differentiator for game-only frames and HDR.
4. Direct ext-image-copy-capture: no picker on wlroots, COSMIC and Mir.
5. X11 (XComposite and XShm).
6. Optional KMS helper: native packages only, off by default.
7. GL interposer.

## Sources

- https://gitlab.gnome.org/GNOME/mutter/-/merge_requests/3537
- https://discourse.gnome.org/t/re-enabling-nvidia-dma-buf-in-remote-desktop/36637
- https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.impl.portal.ScreenCast.html
- https://bugs.kde.org/show_bug.cgi?id=513749
- https://bugs.kde.org/show_bug.cgi?id=511527
- https://bugs.kde.org/show_bug.cgi?id=480235
- https://www.github.com/emersion/xdg-desktop-portal-wlr/releases
- https://www.github.com/hyprwm/xdg-desktop-portal-hyprland/releases
- https://wiki.hypr.land/Hypr-Ecosystem/xdg-desktop-portal-hyprland/
- https://wiki.archlinux.org/title/Gamescope
- https://git.dec05eba.com/gpu-screen-recorder/about/
- https://git.dec05eba.com/kms-server-proxy/about/
- https://github.com/nowrep/obs-vkcapture
- https://forums.developer.nvidia.com/t/nvfbc-on-geforce/54460
- https://wayland.app/protocols/ext-image-copy-capture-v1
- https://phoronix.com/news/Wayland-Merges-Screen-Capture
