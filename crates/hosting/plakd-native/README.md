# plakd-native

Repository-only native host runtime foundation for Plak.

Owns the standalone native runtime subsystems that sit below the native host
actor shell:

- `config`: strict closed TOML configuration (`host.toml`)
- `holder`: exclusive `flock` custody on `<state_dir>/host.lock`
- `storage`: per-actor SQLite file layout and checkpoint/forget management
- `backup`: atomic SQLite-only snapshots with bounded retention and pre-migration triggers
- `auth`: hashed bearer token store, HMAC-SHA256 web session cookies, and local Unix admin peer identity
- `http_client`: SSRF-guarded public web transport, operator gateway transport, and operator MCP transport
- `runner_link`: in-process runner-link WebSocket rendezvous relay and `RelayLegOpener`
- `notify`: systemd `sd_notify` readiness/shutdown helper on Linux
