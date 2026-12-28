# plak-client

The client side of [Plak](https://github.com/N0xMare/plak): configured hosts
and their credentials, an authenticated wire protocol 14 connection with
request correlation and keepalive, the host's JSON routes, and a session API
that attaches, prompts and waits. The `plak` command line is built on it.
`Connection::split` gives a client one half that sends requests and one that
receives everything else. On wasm32 the crate is only the protocol exchange
(`wire`) and the transcript (`view`), without sockets, timers or files.
Repository-only; no supported Rust API.
