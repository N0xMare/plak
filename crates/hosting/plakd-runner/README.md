# plakd-runner

The runner-machine side of [Plak](https://github.com/N0xMare/plak): the
runner home, the native runner daemon's serve and bridge, the outbound edge
uplink, and the `git`/`jj` workspaces the daemon serves. It holds no provider
credential and runs no model, Code Mode or agent tree. `plakd` and the
standalone `plak-runner` build on it. Repository-only; no supported Rust API.
