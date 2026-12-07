# plakd-gateway

The credential gateway service of [Plak](https://github.com/N0xMare/plak):
its listeners, caller keys, kill switch, audit and the account worker behind
the admin verbs. It holds the home's API keys and subscription logins and
relays provider calls for them; it runs no runner, Code Mode engine, session
store or agent tree. `plakd gateway` and the standalone `plak-gateway` build
on it. Repository-only; no supported Rust API.
