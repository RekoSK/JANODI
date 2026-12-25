# JANODI

**Just another notification on dynamic island**

JANODI is a Rust notification daemon for Linux Wayland. It stays hidden until an alert arrives, pops in as a circular icon at the top center of your display, and scales horizontally into a compact pill showing the sender app and title. Hovering over the pill morphs it into the full notification card.

## Install

Download the package for your system from [v1.1.0](https://github.com/RekoSK/JANODI/releases/tag/v1.1.0). These builds are for x86-64 Linux on Wayland with layer-shell support.

On Debian 13, run `sudo apt install ./linux-amd64.deb`.

On Arch Linux, run `sudo pacman -U ./janodi-1.1.0-1-x86_64.pkg.tar.zst`.

You can also extract `linux-x86_64.tar.gz` and run `./janodi`. The archive uses your system’s GTK 3, gtk-layer-shell, Wayland and glibc 2.39 or newer.

Try `janodi --demo` first. To use JANODI for desktop notifications, disable your other notification daemon and start `janodi`. The Arch package also sets up autostart.

## Build and try it

You need Rust 1.88 or newer, GTK 3.24, gtk-layer-shell 0.6 or newer, libwayland-client, and `pkg-config`. JANODI runs on Wayland compositors that expose `zwlr_layer_shell_v1`, such as Hyprland and Sway. The daemon also needs a session D-Bus.

On Arch Linux, the system packages are `gtk3`, `gtk-layer-shell`, `wayland`, and `pkgconf`. The optional `libnotify` package provides `notify-send` for testing.

```sh
cargo run --locked -- --demo
```

Demo mode opens a stack of sample notifications with live progress, a rich body with formatting and a link, text with and without titles, icons, actions, a long scrollable message, a grouped message, and low and critical urgency. Scroll over the island or use the expanded card's arrows to browse. In a long message, scroll over the header to change samples. Your regular notification daemon keeps handling desktop alerts. Press Ctrl+C in the terminal to quit JANODI.

## Handle desktop notifications

The session bus gives `org.freedesktop.Notifications` to one daemon at a time. Stop your current notification daemon before starting JANODI.

```sh
cargo run --locked
```

In another terminal on the same desktop session, send a notification.

```sh
notify-send -a Discord -i folder "Alex" "3 photos from Camera are ready to view."
notify-send -a Files -i folder -h int:value:65 "Copying files" "Backing up to the external drive."
```

An integer `value` hint sets the snake progress bar in the pill and the expanded card. Send another notification with the same replacement ID to update it in place.

Notification bodies support `<b>`, `<i>`, and `<u>` formatting, `<a href="…">` links for HTTP, HTTPS, and mail addresses, and `<img src="…" alt="…"/>` previews from local absolute paths or local file URIs. Previews support PNG, JPEG, and WebP when its Pixbuf loader is installed. On compositors that support on-demand layer focus, click the expanded card's background to focus it, then use Tab and Enter to open a link.

```sh
notify-send "Backup complete" '<b>240 files verified.</b> <a href="https://example.com/report">View report</a>'
```

Run `cargo install --locked --path .` to install the `janodi` command. To start it at login, launch that command from your compositor's startup configuration in place of your previous notification daemon.

## Use the island

- **Stacked bursts with quick switching**: Notifications that land in a row before the active alert goes away stack together (`1/N` newest → `N/N` oldest), adding `< 1/4 >` arrow controls in the expanded card (and a counter badge on the compact pill) that morph the box to each notification's size while fading text out and in. If you are already browsing older alerts (`2/N…N/N`), newly arriving alerts join at `1/(N+1)` without yanking focus away.
- **Compact pill → full card on hover**: New alerts pop in as a circular icon, then expand on the X axis to show the app header and title. Hover over the pill to open the full notification box with body text and action buttons.
- **Hover & auto-hide**: Once opened, the full notification box stays open as long as the cursor hovers inside it. Moving the cursor outside collapses it back to the compact pill for `5s` before hiding (hovering again resets the timer and re-expands it). Unhovered alerts also auto-hide after `5s`, and clicking `×` or clicking outside while expanded hides immediately without eating input underneath.
- **History & control commands**:
  - `janodi history` — print stored notifications (newest first)
  - `janodi history --json` — print JSON for scripts or ReCircles (`--older` excludes an on-screen alert; `--limit <N>` caps results)
  - `janodi count [--older]` — print the number of stored notifications
  - `janodi remove <id>` — remove a notification by ID
  - `janodi clear` — clear archived notification history
  - `janodi hide` — hide the currently visible notification into history
- **Shared ReCircles theme**: JANODI inherits its theme, colors, translucency, blur, high-contrast, scale, font, and animation settings from `$XDG_CONFIG_HOME/reko/reko.json` (`~/.config/reko/reko.json` by default), creating it if missing and reloading changes live.
- Use `--no-animation` for immediate transitions.

To open JANODI’s history in [ReCircles](https://github.com/RekoSK/ReCircles), run `recircles --run notifications`.

[Desktop Notifications Specification](https://specifications.freedesktop.org/notification/latest-single/) · [GTK Layer Shell](https://github.com/wmww/gtk-layer-shell)

## License

JANODI is licensed under the [GNU General Public License, version 3.0 only](LICENSE).

Copyright © 2026 Andrej "Reko" Revák.

Third-party licenses and binary release instructions are in [LICENSES](LICENSES/README.md).
