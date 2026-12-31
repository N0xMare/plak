# Plak on one Linux machine

This page takes one Linux machine with systemd from nothing to a first
session. The gateway, the host and the runner each run as a user of their
own, start with the machine and need nobody to be signed in. For other
layouts, see [Native self-hosting](self-hosting.md).

Commands start with `sudo` where they need it. Run all of them from your own
account.

## 1. Install the programs

Get `plak`, `plak-gateway`, `plak-runner` and `plak-host` from one release or
one checkout; see [Getting started](getting-started.md#install-the-executables)
and [Build and initialize](self-hosting.md#build-and-initialize). The services
run as other users, so put the programs where every user finds them. After a
build from source, run in the checkout:

```sh
sudo install -m 755 target/release/plak target/release/plak-gateway \
  target/release/plak-runner target/x86_64-unknown-linux-musl/release/plak-host \
  /usr/local/bin/
```

After `install.sh`, take them from `~/.local/bin` instead.

## 2. Create the users

```sh
sudo useradd --system --create-home --home-dir /var/lib/plakgw --shell /usr/sbin/nologin plakgw
sudo useradd --system --create-home --home-dir /var/lib/plakhost --shell /usr/sbin/nologin plakhost
sudo useradd --system --create-home --home-dir /var/lib/plakrunner --shell /bin/bash plakrunner
sudo loginctl enable-linger plakrunner
```

`plakgw` holds the provider credentials, `plakhost` the conversations, and
`plakrunner` runs the agents' commands. An agent can read and change all that
`plakrunner` can, so keep the three apart.

The runner starts its daemon through its user's service manager. Without
`enable-linger` that manager runs only while the user is signed in, and no
session can start after a reboot.

## 3. Start the gateway

```sh
sudo -u plakgw -H plak-gateway init --tcp 127.0.0.1:8181
```

Save this as `/etc/systemd/system/plak-gateway.service`:

```ini
[Unit]
Description=Plak credential gateway
Wants=network-online.target
After=network-online.target

[Service]
User=plakgw
UMask=0077
ExecStart=/usr/local/bin/plak-gateway serve
TimeoutStopSec=60
Restart=on-failure

[Install]
WantedBy=multi-user.target
```

Start it, and give it one provider account. This one is the OpenAI API, whose
key you enter when asked; for others, see
[Sign in to an account](getting-started.md#sign-in-to-an-account).

```sh
sudo systemctl daemon-reload
sudo systemctl enable --now plak-gateway
sudo -u plakgw -H plak-gateway key set openai
sudo -u plakgw -H plak-gateway key check openai
```

The gateway needs a moment to start. When a command cannot reach it, run the
command again.

## 4. Start the host

Make the host's files, and give it a key for the gateway. `--relay` names the
accounts that it may use; repeat it for each that you added:

```sh
sudo -u plakhost -H plak-host init --listen 127.0.0.1:8787 --web-origin http://127.0.0.1:8787 \
  --deployment private --gateway-url http://127.0.0.1:8181
sudo -u plakgw -H plak-gateway caller add host --source 127.0.0.1/32 \
  --relay openai --key-out /var/lib/plakgw/.plak/host.key
sudo install -o plakhost -g plakhost -m 600 /var/lib/plakgw/.plak/host.key \
  /var/lib/plakhost/.plak/host/gateway.key
sudo rm /var/lib/plakgw/.plak/host.key
```

Save this as `/etc/systemd/system/plak-host.service`:

```ini
[Unit]
Description=Plak actor host
Wants=network-online.target
After=network-online.target

[Service]
Type=notify
User=plakhost
UMask=0077
LimitNOFILE=8192:524288
ExecStart=/usr/local/bin/plak-host serve
TimeoutStopSec=90
Restart=on-failure

[Install]
WantedBy=multi-user.target
```

Start it and push its first settings, for the account from step 3:

```sh
sudo systemctl daemon-reload
sudo systemctl enable --now plak-host
sudo -u plakhost -H plak-host settings init --principal local@localhost --account openai=lead --push
sudo -u plakhost -H plak-host doctor
```

## 5. Pair the runner

Give the runner the token for the host's relay and a folder to work in:

```sh
sudo -u plakrunner -H mkdir -m 700 /var/lib/plakrunner/.plak /var/lib/plakrunner/.plak/edge \
  /var/lib/plakrunner/src
sudo install -o plakrunner -g plakrunner -m 600 /var/lib/plakhost/.plak/host/runner-relay.token \
  /var/lib/plakrunner/.plak/edge/relay.token
sudo -u plakhost -H plak-host runner invite build --deployment private
```

The last command prints a `plak-runner init-edge` command. Run it as
`plakrunner`, with the token's path and the folder filled in:

```sh
sudo -u plakrunner -H plak-runner init-edge --home-id <home-id> --host-key <host-key> \
  --url-template 'ws://127.0.0.1:8787/v1/private/{fingerprint}/<home-id>' \
  --token-file /var/lib/plakrunner/.plak/edge/relay.token \
  --runner-name build --root /var/lib/plakrunner/src
```

Save this as `/etc/systemd/user/plak-runner.service`:

```ini
[Unit]
Description=Plak workspace runner

[Service]
UMask=0077
ExecStart=/usr/local/bin/plak-runner connect --edge
Restart=on-failure
RestartSec=5

[Install]
WantedBy=default.target
```

It is a unit of the user's own service manager, which needs systemd 254 or
newer. Start it there:

```sh
sudo systemctl --user -M plakrunner@ daemon-reload
sudo systemctl --user -M plakrunner@ enable --now plak-runner
```

`init-edge` also printed a `plak-host runner pair` command. Run it as
`plakhost`, and check that the runner is online. When `pair` says that it is
offline, wait a moment and run it again:

```sh
sudo -u plakhost -H plak-host runner pair build --relay <relay-url> --runner-key <runner-key> --os linux
sudo -u plakhost -H plak-host runner list
```

## 6. Start a session

Put something to work on into the runner's folder:

```sh
sudo -u plakrunner -H git clone https://github.com/<you>/<project>.git /var/lib/plakrunner/src/<project>
```

For a private project, `plakrunner` needs credentials of its own.

Make a token for this device, in a new file that only you can read, and give
the file to `plak`:

```sh
mkdir -p -m 700 ~/.config/plak
token=$(mktemp ~/.config/plak/home.token.XXXXXX)
sudo -u plakhost -H plak-host token add --name cli --principal local@localhost > "$token" || rm "$token"
```

If that printed no error, go on in the same shell:

```sh
plak host add home http://127.0.0.1:8787 --bearer-file "$token" \
  --machine build --workspace /var/lib/plakrunner/src/<project> --default
plak status
plak run "How do I run this project's tests?"
```

`plak run` sends a live model request and prints the answer. For a window
instead of a command line, see [The Plak app](app.md).

## When something does not start

```sh
sudo systemctl status plak-gateway plak-host
sudo journalctl -u plak-gateway -u plak-host
sudo systemctl --user -M plakrunner@ status plak-runner
sudo journalctl _SYSTEMD_USER_UNIT=plak-runner.service
```

[Troubleshooting](troubleshooting.md) explains the messages. To update, follow
[Back up and upgrade](self-hosting.md#back-up-and-upgrade).
