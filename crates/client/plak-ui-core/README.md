# plak-ui-core

The rules every [Plak](https://github.com/N0xMare/plak) UI shares, with nothing
to draw: the session list and its groups, the connection status, one open
transcript with its tool groups, display identities and the reading of rows the
host cut, the messages sent to each session until it shows them, the queue, the
files of the session's folder and what changed in them, what is asked before a
session is archived, what to tell a user who looks elsewhere, the machines'
readings while a UI watches them, the gateway's accounts with their limits and
use, signing in to them and the check of each provider's link, what the user
decides once the open session's account reached its limit, the session about to
start with its defaults and its one creation, and the edits of the host's
settings until they are saved. A UI passes actions and the time in, and gets
back what changed and what to send. It opens no socket and reads no clock: the
UI sends each request over its `plak-client` connection, makes each call of a
JSON route, runs each wait, and passes the results back.
Repository-only; no supported Rust API.
