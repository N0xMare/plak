# The Plak app

The Plak app is a window onto your sessions on Linux and macOS: it starts
them, shows them live, and shows your machines, usage and settings. It is a
client like [`plak`](cli.md) and needs a running [host](one-linux-machine.md).

It lives in a private repository for now, so there is no public download. The
steps below need access to that repository and the pinned Rust toolchain.

## Install on Linux

Build it in the repository's `app` folder, and install it with the entry and
the icon that a desktop shows for it:

```sh
cargo build --release --locked
sudo install -Dm 755 target/release/plak-app /usr/local/bin/plak-app
sudo install -Dm 644 linux/codes.tars.plak.desktop /usr/local/share/applications/codes.tars.plak.desktop
sudo install -Dm 644 web/icon.svg /usr/local/share/icons/hicolor/scalable/apps/codes.tars.plak.svg
```

The app loads the system's window, keyboard and graphics libraries when it
starts. On Debian and Ubuntu:

```sh
sudo apt-get install libwayland-client0 libxkbcommon0 libxkbcommon-x11-0 mesa-vulkan-drivers
```

| Without | What happens |
| --- | --- |
| `libxkbcommon-x11-0` | On an X11 desktop, no window opens. Not every system installs it. |
| `libxkbcommon0` | On a Wayland desktop, the app ignores the keyboard. |
| `mesa-vulkan-drivers`, or your GPU's own Vulkan driver | The app draws on the CPU, which is slower. |

Only a terminal shows the reason. When a click on the icon opens no window, run
`plak-app` in one.

## Install on macOS

Run `tools/mac-app` in the `app` folder. It builds `target/mac/Plak.app`,
signed for that Mac only.

## Connect

The first window asks for the host's address and a device token. Make the
token on the host's machine, as the user that runs the host:

```sh
sudo -u plakhost -H plak-host token add --name linux --principal local@localhost
```

It prints the token once. Enter it with the address, which is
`http://127.0.0.1:8787` when the host runs on the same machine as in
[Plak on one Linux machine](one-linux-machine.md). Give each device a name and
token of its own, so that you can revoke a lost one with
`plak-host token revoke <name>`. Whoever sees the token can use it, so clear the
terminal afterwards, and revoke a token that others saw.

Hosts that `plak host add` saved on this machine need no new token: choose one
of them in the first window.
