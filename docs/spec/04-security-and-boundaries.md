# Security and boundaries

Plakd is an agent harness, not a sandbox. Model output, remote inputs,
workspace content, configuration and persisted bytes are data, not authority.
Native code and the operator's account remain trusted. Responses Lite's
policy fixes its authenticated prefix and header; it grants no Platform fallback.

## 1. Trust boundaries

The human is the operator. Child authority stays within explicit grants,
its own tier and bound account, not the parent's tier or credentials.
Adoption is explicit and three-way, never a commit or destruction of the
only copy. Recovery followup requires the authorized direct parent and
exact current attempt; settle and revalidate before fresh work, never
replay or rejoin uncertain work. Owed recovery/continuation, live ownership
and unresolved effect or workspace evidence still refuse. Preserve the
workspace-change warning. Ordinary mail confers no acknowledgement;
operator recovery is separate.

Consumers reach runtime through the typed facade, not product read models.
Hosted construction is restricted to production and the private
repository test kit; test registrations grant no supported auth/rebind override.
Provider decoders enforce independent wire, event and retained-payload
bounds without partial canonical acceptance. Responses counts terminal
events; Chat counts wire comments. Neither capacity nor continuation
relaxes validation/cancellation/deadline. A typed Responses
`end_turn: false` commits the accepted intermediate round/usage and
continues the same bounded turn; it does not grant tools, and a provider
pause fails the turn instead of resuming. Prepared execution revisions must match before
preflight; this guard does not itself change exact reopen.

### 1.1 Shells are the widest boundary

The read-only tier fences dedicated writes, not shells. Forking
separates checkouts by convention; isolation requires a VM or container.
Occupancy admits only the enrolled process tools; lowering grants no new
effect or child authority.
Changed occupancy or native-exec identity requires carry, not exact reopen.

MCP stdio starts host-authority services from frozen operator argv and
curated environment; the advertised workspace is only a hint. Resolve
named secrets at spawn; missing required local secrets refuse at bind.
HTTP uses only the frozen operator endpoint (§2.8), without proxies
or redirects; model destination policy does not cover operator URLs.
Secret headers stay in the transport, not metadata or diagnostics.
MCP routing headers cannot replace configured credentials or change the
destination. An expired session cannot authorize replay.

Freeze listings and closed lowered schemas at bind; later listing changes
do not grant tools, and mismatched live definitions or invalid arguments
refuse unsent. Every MCP tool is mutating regardless of server-supplied
annotations, and dispatch is
exclusive per server regardless of annotations. Write ahead; possibly acted calls are unknown and not
replayed. Results carry the untrusted-data label and no stderr. The client
has no resource, prompt, sampling or elicitation authority.

Provider terminal refusal may discard provisional text, reasoning and
requested client tools without synthetic outcomes. It cannot erase
pending or executed effects, earlier history or hosted reconciliation.

## 2. Enforced versus convention

### 2.1 File tools are path-contained

Construction canonicalizes root and absolute cwd and verifies containment.
Tool arguments first become relative suffixes: absolute paths require the
canonical root as a lexical prefix; parent, root and prefix components refuse.
Each operation rechecks the root's identity and examines every component
beneath it without following links: any symbolic link refuses as
`SymlinkEscape`, and a file parent refuses as `NotADirectory`. Containment is
checked before each operation and is not race-free against a concurrent
same-user writer; shells are the wider boundary anyway (§2.2). Process cwd
rechecks canonical containment, not later shell access.

Reads and mutations accept only regular files within size bounds; query roots
may also be directories. Agent listing and search walks are bounded, follow no
symlinks, count skipped entries and exclude case-insensitive Git/JJ
administration; there is no global or parent ignore authority. Edit batches
preflight all entries, compare content or absence before publishing, and write
each file through a temporary file and atomic rename. Refuse `.git` and `.jj`
components for edits in any letter case, not `.plak`.

Operator Files/Changes are narrower: saved-workspace only, refusing absolute,
traversing, bad UTF-8, NUL or administrative requests and paths that resolve
outside. Skip bad UTF-8 result names with a count. Protect the product home and
resolved XDG Plak state in both overlap directions on the execution machine.
An identical spelling on another machine
confers nothing. Use bounded, cancelable work; audit only validated
session/node ids, never paths, content or tokens. Changes is a separate
fixed-query executor (§2.6).

**Job output.** Text read only, for the exact spelling issued to the
same session and branch in this process. Other job-prefix paths refuse before
I/O. Never persist or reissue admission. Reads open the private jobs directory,
require a private regular file and stop with a typed error if the file was
evicted or replaced. Stream bounded pages and lines; don't claim completeness
past the bound.

**Skills.** The user skill root existing at construction or attach is fixed.
Remote reads use the runner's home and root, never a host fallback. Project
skills use ordinary paths, and discovery rejects roots or links that resolve
outside. User skill reads require an absolute path below the root without dot
or parent components, resolve canonically inside it and read a bounded regular
file. Stop need not await a stalled peer. There is no search, list or write.

### 2.2 Shells are not constrained

Arbitrary argv always requests destructive and network-capable authority.
Start with empty env and the captured PATH/HOME defaults; no environment
or credential delegation exists. Use a physical nonroot
HOME, not durable descriptor material; basename lookup uses only absolute
PATH entries. A literal `process_session_start` command preserves argv and
stdin and never inserts a shell. JJ copies enforce an upward
repo discovery ceiling even for absolute Git and env-aware gix; restore it
after profiles and override service env. Explicit or hostile access is outside it.

Own each process group through pipe join and bounded TERM/KILL, never signal
after reaping its leader. Leader exit alone does not settle live members:
positive evidence promotes leftovers; incomplete/unknown scans do not
prove absence or promotion. Zombies do not count. Complete independent
absence scans must be fresh to the ownership/termination phase.
Procfs visibility limits and escaped descendants are residual risks.
Joined leaders without proven cleanup transfer to a reaper. Stop, release,
attempt end and hard cap terminate the group. Ordinary tool PTYs ignore
HUP for joined leftovers; macOS may revoke output after leader exit.
Host loss relinquishes leftovers, never signals stored PIDs. No current
path releases them alive; a stored `released` row records relinquished
ownership, not exit (chapter 01 §8.5). Process-group cleanup is not containment.

### 2.3 What the containment descriptor says

`Runner` is the only execution class that runs tools; the in-process host
backend is the local runner, and a wasm32 host without tools has no
filesystem, process or network authority. Files use the no-follow
containment of §2.1 on every platform; processes and network inherit executor
authority, including services. Validate against the runner's own OS tag
and refuse unsupported tags or mismatched axes. Fakes declare simulated
processes and denied network, not host authority. A descriptor is not an
effect grant or proof of backend identity. A stronger requested sandbox
fails closed; no setting, probe or degraded containment is offered.

### 2.4 The copy shim is basename-only

The copy shim intercepts basename Git/JJ only; absolute binaries and
custom libraries can bypass it. JJ copies block the unsafe backend/repo
operations and inject tracked-secret and immutability policy by convention.

### 2.5 What the harness does not promise

Human approval is not a default tool pause; only coordination effects use
approval, and the hosted host requests none. Credentials are private plaintext, not an OS keychain. Native
code, a malicious same-UID writer and coherent whole-home/VM restore are
outside the protection boundary.

### 2.6 Plak's own git steps

Operator Changes is not the occupancy query executor or a supported operator
execution seam. It runs fixed read-only `git status` and `git diff` against a
captured canonical repository with no client path, argv or revision authority.
Output is bounded at every source, including unmerged stages and binary
diffs; overflow refuses rather than presenting clean, and omissions are
reported. Resolve canonical Git outside the workspace using absolute PATH. Run
with an empty environment, sanitized PATH and fixed settings that disable
external config, hooks, external diff, prompts, credentials and submodule
recursion. Untracked entries are listed, not diffed. Noncolocated JJ is
unsupported; colocated is labeled Git. Stream bounded pipes, kill on limit,
cancel or drop, and never signal a reaped leader's group. Before invoking `git`
on a checkout, Operator Changes refuses unverified `.git`/`commondir` redirects
(admitting only a direct `.git` directory, a worktree whose admin `gitdir`
points back to the checkout, or a submodule under an ancestor superproject
whose `core.worktree` points back), alternates, git-directory symlinks outside
`hooks`, path-traversing pack/reftable lists, and repository config directives
(`include`, external excludes/attributes/orderfile/worktree/refstorage, and filter
drivers); on a runner, every `.git`/`commondir` pointer also stays inside
admitted roots and outside protected homes. Repository content
such as attribute files is data: the bounds, not attribute auditing, limit what
a hostile repository can cost.

Product Git mutations strip inherited relocation, config and identity controls,
disable hooks, prompts and fsmonitor, disable external diff, and use private
operation scratch. Never recurse into submodules or ignored-only trees. Keep
tree-scoped markers and pins until their recorded removal; automatic cleanup
retains unadopted work, explicit discard relinquishes it. Recover unrecorded
same-id copy/branch/registration before mint.

A clone of a project's repository is the one git step that uses the machine's
own git configuration, credential helpers and SSH keys, and for github.com
its `gh` login. It runs before any session has files there, without hooks,
prompts or submodules. An HTTPS or SSH address may use either of the two,
since the machine's configuration may turn one into the other, and a `file://`
address only local files. A repository
address is untrusted input: `plakd_wire_types::projects::Repository` admits
only plain addresses of those three kinds, without credentials, a query or
anything `git` could read as an option or a remote helper; every type that
holds one admits it while decoding, and it follows `--` on the command line.
A `file://` address holds no `%`, which git would decode after the check.
git's error text repeats its configuration, which may hold a password, so it
never leaves the machine: a failed clone answers one of a few fixed reasons.

A repository's own files can send git elsewhere. Plak does not work out where:
it refuses a checkout, or a `file://` source, that has a link in its git
directory outside `hooks`, a `commondir` or alternate object store, or
configuration that names another file, a `core.worktree` or a store of
branches with an address. The git directory is the `.git` of the main folder,
or the record of a worktree there; for a jj workspace it may be the one in
jj's own store. `.git` and `.jj` are not links, nothing below `.jj` is one, and
a `.git` beside `.jj` passes the same rule, because jj opens it. Then git
itself must find a checkout there, whose top folder and git directory are the
expected ones, so a bare repository is refused; jj needs no such checkout.

One function reads every pointer: a `.git` file, a worktree's `commondir` and
`gitdir`, and jj's `repo` and `git_target`. It ends the path where the tool
that reads it does, and goes the way the system goes. A pointer that leads out
of the roots, nowhere, or over a link is refused, also when the link leads
back; git and jj write resolved paths. The way from one root to another may
pass the folders that hold both. git and jj also keep lists of files beside
each list: git's reftables and packs, and jj's tables. A name with a `/` in one
is refused.

One function makes this check, and no project read starts `git` or `jj` in a
folder, or lists what its git data names, without it: to describe or list a
folder, to name its main folder, to save it for a project, to reuse a finished
clone or to start a project's session. A refusal names its kind; the list of
clones leaves the folder out. A listing reads what the checkouts of one clone
share once, and tells from its settings whether git would accept an ordinary
one; every other read checks all of it anew. The check sees the folder as it is
then: a process that swaps a file between the check and the read is not
stopped, and could read the same files itself. Git reads of a folder fetch no
missing object. `git status` follows the `.git` of a repository inside the
folder, so Plak looks for one first, without following links, and reports the
number of uncommitted files as unknown unless git ignores the folder that holds
it. jj does not enter such a folder. The number is unknown too if a name in
git's index leads out of the folder. A clone starts git in `/`, so it does not
read the root it goes to.

`gh` lists the repositories of the login the machine already has. The runner
asks for their names, addresses and visibility, never for a token, and passes
on neither its error text nor a repository whose address is not admitted. No
GitHub credential reaches the host, the relay or the gateway.

JJ workspace operations run the `jj` CLI under the same bounds (chapter 03
§6.2): neutral Git environment, no user or repository JJ configuration,
pager, fsmonitor or signing, private scratch and a process-group kill at the
deadline. Provenance refs use Plak's own Git steps above. An unreadable object
or an inconclusive ancestry query is a refusal, not evidence that an object or
dependency is absent.

### 2.7 Network destination policy

The common HTTP transport admits HTTPS and plain HTTP only to a numeric
address literal: the two loopback literals, and, for an operator-configured
endpoint alone, a private address (RFC 1918, the RFC 6598 shared range and
IPv6 unique local addresses outside the instance-metadata prefix). Plain
HTTP never names a host and never reaches a public, link-local or
IPv4-mapped address. The transport supplies neither a proxy nor redirects. Exact route,
audience and URL checks are independent. If the client does not choose the
destination, check AddressPolicy on the exact resolved connect address and
every fresh connection, including embedded IPv4 in IPv6. Chapter 01 §13.1
and the HTTP policy own address classes. Fixed provider/catalog/OAuth and
operator-configured MCP origins do not install that destination filter.

### 2.8 Network fetch by Plak

`fetch_url` alone chooses the destination from model input. Admit only
public resolved addresses and verify the actual connect address on every
hop. Refuse local/metadata names, credentials and HTTPS downgrade; no cookies,
proxy credentials or auth. A refusal names the host and refused class,
never the resolved addresses. Bound redirects, bytes, parsing and duration;
never follow links from the fetched page. Result text is labeled untrusted data. Public URLs can still disclose
anything put in their path or query.

The native shell isolates the SSRF-guarded, public-only `fetch_url` client
from gateway and MCP transports. It checks every resolved address before
connecting. Only operator-configured destinations may use the private
HTTP policy of `Origin::private_http`; they grant no exception to model
fetches. Other MCP clients require HTTPS or literal loopback.

A Worker line fetches over the isolate's own Fetch, which reports no connect
address. The pack refuses local and metadata names and every non-public
literal address on each hop, redirects included, and the outbound refuses
names that resolve to non-public addresses: Cloudflare's Fetch, and the
local `workerd` deployment's `internet` service, which allows `public` only
(`deploy/cloudflare/host/local/plak-local.capnp`). That outbound reaches no
service binding and never carries the gateway key. The Cloudflare deployment
sets `global_fetch_strictly_public`, so a URL on the deployment's own zone
enters through Cloudflare's front door under the zone's Access and security
settings; without it Fetch would reach that zone's origin behind them.

### 2.9 Runners

The host reaches runners only through the edge carrier below; it never
dials them over SSH. Shell authority is the runner
user's. Private same-UID daemon socket and lifetime lock prevent
peer spoofing/replacing a live socket. Stdio is just a bridge.

`plak-runner connect --edge` opens an outbound WebSocket to the relay.
Cloudflare uses WSS and Access; objects reach the relay by cross-script
binding. Native hosts run the relay in process and accept a separate
one-line bearer credential. Use WSS except for literal loopback
`ws://127.0.0.1` or `ws://[::1]`. Even on loopback, runner frames travel
inside the TLS 1.3 carrier with pinned RFC 7250 Ed25519 raw public keys
([`carrier.rs`](../../crates/hosting/plakd-core/src/hosted/cloud/runner/carrier.rs)).
Ingress authenticates and scopes each role
and machine, but ingress credentials confer no runner or home authority.
Use distinct ingress and endpoint keys per role and deployment. Keep
private endpoint keys and ingress credentials in endpoint-private
storage, out of relay bindings, logs and the repository. The runner
pins the host endpoint key in consent; the host pins the runner key at
pairing. Rotate pins only by explicit re-pair. Revocation closes
affected channels and denies new handshakes.

Mutually authenticate the pinned endpoint keys on a fresh channel before
accepting runner frames. Bind home, machine, roles, carrier version and
protocol label to the transcript. Authenticated encryption protects
strictly ordered application records; reject any authentication or order
failure and close the channel. Ingress credentials and private keys do
not cross this channel. Cloudflare is in the trusted computing base when
it hosts an endpoint; a compromised relay alone can neither impersonate
an endpoint nor read runner frames. The relay forwards bounded traffic,
not owner or job authority.

The uplink never answers or generates host frames. On a channel opened for
readings it sends only its machine's readings (chapter 01 §8.4), after the
same authentication and consent as a bind. A process is listed by its
program's name, never its arguments, which can hold secrets. Only a command
that a line of the asking home runs adds that command's outline, made by the
daemon as in section 5; another home's looks like any other process. Every
principal of a home sees all of that. The minute report, which the relay can
read, carries no process.

An operator may additionally opt into a direct read-only telemetry listener
(`[telemetry]` in `runner.toml`) for native clients over loopback, Tailscale
(`100.64.0.0/10`, `fd7a:115c:a1e0::/48`), or explicitly opted-in private LAN
(`allow_lan = true`, RFC 1918 / IPv6 ULA); wildcard, public, link-local, and
IPv4-mapped IPv6 addresses are always refused on both config and bound sockets.
The listener never runs HTTP, uses a dedicated Ed25519 keypair cryptographically
distinct from every `[edge]`/`[edges.*]` key and all protected runner files,
authenticates clients over TLS 1.3 with mutually pinned RFC 7250 raw public
keys and `runner_id`-bound ALPN (`plak-telemetry/v1`), revalidates
`runner.toml` live so removing a client from `authorized_clients` (or disabling
`[telemetry]`) terminates active streams and blocks re-authentication, caps
concurrent clients and frame sizes (`DIRECT_TELEMETRY_MAX_FRAME_BYTES`), and
exposes strictly read-only machine metrics with all `Process::plak` outlines
stripped and process rows re-sorted independent of Plak ownership. Client
private keys enforce owned `0700` directories, single-link `0400`/`0600` files,
`O_NOFOLLOW`, bounded reads, atomic publish, and `zeroize`. Direct telemetry
confers zero job, shell, workspace, or host authority. Browser/WASM clients
never dial runners directly; they stay under §2.10 (`connect-src 'self'`, no
CORS) and read machine metrics via their Host. Idle carrier probes
use hibernation auto-response and confer no application or owner
liveness. The runner protocol separates active-link liveness from explicit
owner renewal (chapter 01 §8.4). Link loss discards link queues and
credits; reconnect authenticates and binds anew, using existing exact
runner-instance and owner-fenced reconciliation. Raw streams and input
do not replay.

Pair on the runner protocol version and pin the runner key and machine
identity after runner consent for the home ID; the source revision and
flavor are audit evidence only and authorize nothing. A runner on another
protocol version does not pair. Unpaired work refuses unsent; Lines/Ping
inspection never dispatches and sees only own host's redacted lines,
except runner-home inspection across hosts.
Unpair requires terminal job evidence and doesn't edit runner consent.
Machine daemons use the runner env (chapter 07 §3.7). No secret value crosses. Runner stdio resolves named
secrets locally at spawn (uniform missing/refusal), available to all
paired hosts, not host- or server-bound; HTTP never runs there.

Roots (including default/copies) gate placement, not subsequent shell
authority. No overlap with product home. Carry only committed/nonsecret dirt,
not ignored caches; host relays without retaining bundles. Use canonical
machine/root evidence, including offline pins; serialize same-machine
placement/pin writes and local commits under the home lock. Include dormant
local roots and copies. Missing machine evidence requires re-pair,
never local fallback. Remote qualification uses runner-owned paths; the
existing search listing/context exception is documented in 01 §8.4.

Host ID names the home; instance names the current custodian. On the
hosted host each object that binds a runner is its own instance of the
same home: a line instance holds only its line, a tree instance issues
only tree steps, and Home only pairs and reads (chapter 01 §8.4, chapter
02 §4.5). Each actor runs the pinned carrier at the endpoint. The endpoint
key is a Worker secret on Cloudflare and a private file on native. The
relay holds no endpoint key, job or lease.
Each binding object opens its own channel: the relay asks the runner's
primary leg to dial a channel leg and pairs only that leg with the
object's leg, under the same per-leg bounds; a channel that overruns
them, or fails authentication, closes without affecting other channels.
A Home saves a hosted pin only after such a channel proves the runner
key, machine and protocol version and the runner admits the bound home. Only the
line's actual store owner can mint authority, not anyone who knows the owner.
Fence effects, controls, key answers/transfers and acknowledgements by
exact holder/key instance. Durable runner owner floors precede acceptance.
Same-UID processes and duplicated homes are outside that fence's protection.
Transfer or lease lapse stops unpromoted work, reporting bounded evidence,
not terminal events; promoted work survives. Reopen settles unanswered calls
once. Transient loss within lease revokes nothing. Embedded open refuses
daemon-held live lines including held children before recovery. A daemon
of another protocol is never bound, read or adopted; its jobs are unknown
here.
Probe before starting; ambiguous supervisor result is not permission to start.

Paired qualification is same-protocol, ownerless, read-only BuildRead with
verified digest; allowed workspace/skill/config inspection only. No lines,
control/stream, owner registration, sweep or durable records. Unpaired
inspection is separate. Only normal Bind admits owner-bound JobTerminals,
checked against the reloaded owner floor, not adoption or consumption.
Incomplete or mismatched proof cannot settle jobs.

### 2.10 The web endpoint

Both host shells enforce the web ingress policy of §2.12 (chapter 02
§4.5). Every response but the WebSocket upgrade carries an enforced
content security policy:
same-origin script and connect sources, required Trusted Types, and no
framing, objects, base URL or form actions. `'wasm-unsafe-eval'` lets a
same-origin script compile WebAssembly and permits neither JavaScript
`eval` nor inline script. There is no CORS, and ingress strips
`Access-Control-*` and `Set-Cookie` from what objects and assets return.
Browser writes and the `/wire` upgrade require the exact configured Origin;
admin requests carry none and are refused with one. Origin, not SameSite,
blocks other pages. The exact headers live in
`plakd_core::ingress::security_headers`.

Assets are served only after authentication, with one exception. A native
host with a web build answers a signed-out browser at `/` and
`/auth/sign-in.js` with its built-in sign-in page and that page's script,
under the same headers. They name nothing about the host, are never read
from the web build, and give way to its files once the browser is signed
in. The page sends the token only in the body of `POST /auth/login`, never
in a URL, storage or a log. Every other path stays refused, and so does
every request with a refused bearer, to a host without a web build or to a
Cloudflare host.

Bound connections, tickets, message bytes and outbound output, dropping
slow peers. Auth refusals are bare and uniform except an unsupported
method; log categories, never assertions, frame bodies or raw workspace
bytes. Process display follows §5.

### 2.11 Gateway listeners

The native listeners do not terminate TLS. Unix verifies same UID; absent caller key there means local
admin. TCP requires an assigned loopback/tailnet address unless explicitly
allowed, never wildcard, and always a source-scoped caller key. Hash
caller keys and compare in constant time; unauthenticated errors are bare.
A Workers VPC service binding reaches the gateway through a private
Cloudflare Tunnel without a public gateway hostname. The connector MUST
target the gateway's single TCP listener on loopback, never its Unix
socket. The distinct hosted caller key is the sole caller authority on
that path. Scope it to the actual loopback peer and permitted operations
and accounts. Loopback does not identify the connector; forwarded headers,
tunnel access and the service binding confer no caller or local-admin authority.
Remote admin and `login` callers may log in a vacant slot or re-login the
same provider account only. Non-vacant unreadable state is not vacant. Pin the account
at start, compare under store lock and fence at completion; a replacement
returns local_admin_required without writing. The `login` scope permits only
offering, starting, completing, polling, cancelling and reporting logins of
the accounts it names; every other admin call refuses it, and it creates no
named account. Local admin gives and takes it without changing the caller's
key. Pending attempts bind both
principal and account. Narrowed scopes, a removed caller, a rotated key and a
kill switch end the pending attempts they no longer permit, unless their
completion has begun. What they end is settled when they are applied, whatever
is permitted later. A rotated key ends every attempt of its caller.
A call for the account worker is admitted, and permitted again when it runs:
the key it came with must still be its caller's, and the kill switch and the
scopes of that moment decide what it may do or read. A start that crosses a
withdrawal of any account its caller may sign in to is refused, though that was
given back since, before it reads a challenge or records an acceptance. List,
status and login reports are scope-filtered, and a login report also leaves out
the accounts that the kill switch stops; self-disable requires matching scope.

Each product host requires a reachable gateway; Unix must match the
exclusive holder's advertised socket for that home. Startup retries and
doctor/check never accept a different socket or fallback custody. Socket
replacement checks ownership. Verify the private single-link caller file;
Unix sends a caller key only when configured. Bound connections per
listener and admit before allocating relay buffers. Audit metadata only,
including dropped-append counts, not raw diagnostics or replay authority.
A relay may carry a caller's label (`plak-gateway-label`; the hosted host
names the line's tree and agent). The gateway records a bounded plain-text
label in the relay's audit line, drops any other, and authorizes,
schedules or scopes nothing on it.
Do not send audit diagnostics to callers.

Global disable blocks relays/facts/refresh and admin except the local
recovery controls. Cut saves disable first, cancels matching relays and
rechecks concurrent registrations. Drain closes listeners before waiting
for accepted work and retains store custody until writers finish or exit.

Claim, attach and cancel require the originating gateway instance,
principal, exact caller-key generation and originally authorized
account/relay scope. Recheck current caller key, source, account scope
and disable state on each operation. An attach or cancel cannot change the
admitted account, route or prepared fence. Cut cancels producers, closes
matching readers and drops retained output. Journals are memory-only
private session data; do not write, log or export journal contents. Audit
dispatch outcome, detach, reattach, cancel and expiry as bounded metadata
only, not authority.

### 2.12 Host authority

**Native host.** The host OS and service account are trusted with actor
state, runner authority and a scoped caller key, not provider credentials.
A separate `plak-gateway` retains provider custody. Keep host files and
backups private and outside runner roots. `tailscale serve` provides private
HTTPS transport only: no forwarded identity, origin or other proxy header
is trusted. Restrict direct access to the backend listener.

Option 2b separates `user` and `owner` bearer authority (`TokenAuth`,
chapter 02 §4.5). `tokens.toml` stores named SHA-256 hashes, not bearer
values. HMAC cookies grant user access only and depend on a live token;
owner authority never comes from a cookie. The `0600` Unix admin socket
requires a verified same-UID peer, not just filesystem access.

**Cloudflare host.** Cloudflare is trusted (chapter 02 §4.8): it runs the
host code and can exercise the home's authority over
its lines, runners and gateway caller key.

**Cloudflare browser ingress.** A Cloudflare Access application guards the hosted
hostname. The Worker verifies the Access assertion on every request,
including the WebSocket upgrade: signature against the team keys,
audience, issuer and expiry. It requires the exact configured Origin on
upgrades, discards client-supplied identity headers and passes the verified
principal and expiry to the home object as call arguments. The home object
admits only allowlisted principals and closes a socket when its verified
expiry passes. The host sets no cookie of its own. Objects are reachable
only through the Worker's bindings. The browser application serves
GET/HEAD, the upgrade and the same-Origin writes of chapter 02 §4.5; CSP,
framing and CORS rules are those of §2.10. An allowlisted
principal may read the names of directories inside a paired runner's
consent roots (chapter 02 §4.5). That read reaches no file content, no
path outside the roots and nothing through a link, and grants no
workspace: creation still validates the chosen path on the runner. The web static build is an operator-supplied artifact deployed
with the Worker, never checked into the repository. Any deployment may name
one Access service token for a scripted browser client. Its service principal
must also appear in the home's allowlist. Only preview deployments may enable
`HOME_TEST_HOOKS` to stage a runner pin without pairing proof via admin ingress.

**Admin ingress.** The admin route is home-owner authority, equivalent to
editing the home's settings document, including its principals, and its
runner pins. On Cloudflare it requires an Access service token issued only to the home
owner, with its own audience, distinct from browser, runner and uplink
credentials; browser sessions cannot reach it. It serves the owner admin
routes of chapter 02 §3.1: the settings document under compare-and-set,
gateway status, explicit runner pair and unpair, diagnostics, and session
export and import. An export document holds the session's whole root conversation and
named state; it is as sensitive as the session, and `plak export` writes it
`0600` and never over an existing file. Import grants nothing a creation
would not: the runner, machine pin and workspace check of a new session
apply, and the history is admitted only by the seed commitment.

**Cloudflare secrets.** The gateway caller key, hosted endpoint private keys and
Access credentials are per-deployment Worker secrets, distinct per role.
They never enter object storage, logs, wire frames, model input or the
repository, and never cross the runner channel. No provider credential or
refresh token reaches the hosted host (§3.1). Hosted objects reach the
gateway only as the hosted caller of §2.11.

## 3. Credentials

Authentic provider facts, not caller labels, identify accounts. Claude
UUID comes from the grant or its authenticated profile lookup; a joined
refresh/request outcome never widens into another dispatch permission.

### 3.1 Where they live

The gateway alone resolves/holds product provider credentials. Host never
opens provider key files or native custody; embedders can use library-local
custody. Default subscription slots and named slots use distinct private XDG
stores, shared across builds; no fallback into a default.

Named subscription slots use
`$XDG_STATE_HOME/plak/subscriptions/accounts/<claude|codex|grok>/<name>/`.
The directory is the account's lifecycle identity; its `credential.json`,
`compatibility/` and `catalog/` stay inside it. **One process
owns the store**: the gateway service, which holds the store's holder lock;
its login, logout, refresh and key verbs reach it as clients. It
serializes every account write behind one in-process lock and publishes each
record by writing a private temporary file, syncing it and renaming it
atomically. A per-provider private lock file guards compatibility state, and
named-slot creation and removal recheck the slot directory's identity.

Explicit login creates a missing named directory. Abandoned creation removes
only a directory it created that still holds no record. Removing a signed-out
named slot verifies its token-free state, renames it to a hidden trash
sibling, syncs the parent and deletes the trash; credential-bearing slots
refuse. Bare defaults cannot be removed. Named credential slot tokens derive
from the validated name, so copying a record between names refuses as foreign.

One login per machine is required; credential directories must not be copied
across hosts.

Gateway snapshots are account/slot-bound nonsecret catalog evidence, not
credentials or authority. Default API keys prefer the resolver's environment,
then its default home file; malformed/empty override refuses and blocks
set/clear, not silently fallback. No dotenv; no key argv. Named API keys
use only their exact named shelf, without environment/default fallback.
Diagnostics expose only the source or short fingerprint, never a provider
label or key fragment; OAuth labels are not inferred offline.

API and runner secret shelves are disjoint. Config contains
references, never values. Runner
names resolve at spawn in the runner's own shelf, never on the host. MCP
servers authenticate only with named secrets (chapter 02 §2.3); their
values never enter config, definition digests, frozen tool records or logs. Optional log targets are
verified owned regular no-follow opens; unsafe targets degrade logging.

### 3.2 Permissions are verified, not merely set

Open explicit paths, no ambient search. Check that directories are owned and
private and that files are owner-only regular files before reading. Writes
are private (0700 directories, 0600 files) and atomic by temporary-file
rename; unsupported ownership, type or permissions refuse. Use zeroizing
secret buffers, without serialization, Debug or unbounded input.

### 3.3 Refresh is claim-based and crash-safe

Persist the next generation as `Unknown` before sending a refresh or revoke;
only that persisted claim reaches the wire. Proven unsent restores Ready at a
new generation. A transport error other than cancellation, a 408, 429 or
5xx whose whole body arrived, or a 2xx that fails validation before rotation
also restores Ready at a new generation unless the account changed. Once the
provider returns a rotated refresh grant, secondary validation failure leaves
the claim `Unknown`; the superseded grant must never return to Ready. Any
other ambiguous send stays `Unknown` without replay. Finishing
requires a clean, complete, same-account Ready at the matching generation.
Readers never wait for the network round trip and get no secret or dispatch
authority from status. Inactive profiles cannot lease. A changed login
selection forbids borrowing the new grant. SuperGrok can reclaim an
`Unknown` refresh with a new claim, not ambiguous POST replay; Codex and
Claude require new login.

Versioned credential, profile/receipt and recovery formats are refused,
not converted. Older unusable records can retire locally; login warns
when the old grant may remain and requires fresh acceptance as needed.
Newer live state cannot be leased, edited or remotely revoked by ordinary
fiat: explicit confirmed replacement or local logout only, never hidden
conversion. Newer revoked tombstones hold no login. Profile order uses
contract date/revision, not review date; unknown order is newer.
A common classification and remedy drives status, usage, login and
dispatch. Arm login recovery only around actual exchange, after code/
approval; pre-exchange cancel is no effect, drop restores an unchanged
marker, a crash leaves the armed evidence. Pending authority dies with
its connection/host.

### 3.4 Isolation between accounts and routes

Bind exact AccountRef (including normalized named slot), integration
profile, origin/URL, credential audience/authority and route facts. Never
share API and subscription custody, quotas or fallback, and never route
from display labels. Operator actions and remedies name that exact account.
OpenRouter endpoint-list drift is neutral only with equal selected admission
facts; still revalidate fresh evidence, URL/account and generation.

A route's `RouteSpec::pins` is the one pin table for its credential: every
URL the credential may reach, matched exactly on origin, method, path and
query rule. Dispatch, side requests, catalog reads and the gateway's
injection all read it; anything off-pin is refused before a byte is sent.

Replay is exact account/model/configuration/behavior, scoped by its replay
envelope. Messages stable semantic identity is not freshness authority;
Responses opaque items retain producing account across reset, fork and
import. Accountless/unknown codec is unusable. Per-response caps do not cap
accumulated history or authorize dropping replay; validate the entire prefix.
Only a stored continuation cursor naming the exact protocol, route, account,
model and canonical prefix authorizes server-side continuation; any other
cursor falls back to lowering the whole history.

Same-account renewal cannot regress observation/generation or switch origin
or semantic route. Preserve prepared body/plan; accept fresh authority
only at its first-dispatch fence, never Working replay to repair login.
Refresh keeps login selection; re-login changes it. Native wait may admit
a new same-account selection only after exact fresh validation, releasing
slot/gate and remaining interruptible. Not an API-key path. Catalog expiry
requires a fresh exact binding between operations or ends the turn unsent;
no prepared retarget or implicit extra permits. Exact reopen can report a
generic binding mismatch rather than alleging a provider account change.
Claude's admission floor is resolution time, not concurrent sample order.
Codex 401 refresh binds the rejected receipt's exact selection/generation;
legacy payloads without selection refuse login-required, aren't repaired
in place or remotely revoked, and a claim restores them only if unsent.

Under a credential gateway (chapter 01 §7.5) a credential is used only at
the gateway that holds it. The gateway relays a custodied credential only to
its provider's exact pin rows, compared on the logical URL's origin, method,
path and query rule, with the custodied header names equal to the row's;
an off-table origin, path, method or query, a reserved or hop-by-hop header,
a plain entry reusing a custodied name and a malformed header are refused
before any upstream byte. Token, device, JWKS, userinfo and OAuth discovery
endpoints are never relayable. The only profile pin is the Claude
subscription allowance's read-only account profile. The caller uses the
configured carrier without redirects or fallback (chapter 01 §7.5).
A lost reply after possible admission
is not proof of an unsent request and does not authorize a relay-client
resend. The gateway follows no redirect (a 3xx is relayed unchanged) and
never retries an upstream request. Reattachment reads only the exact
admitted response, under both original binding and current caller checks
(Section 2.11). It acquires no provider credentials; a generation refresh does
not replace that admission. Chapter 01 Section 13.1 governs upstream connections.
Inference credentials remain per-request headers. The
gateway reserves its aggregate relay-buffer budget before reading incoming
relay bodies (chapter 02, credential gateway).

For `openai-compat`, the gateway latches the one exact POST URL its own
configuration names and reports that pin's digest; a route requires the
digest of its own endpoint, so a home and a gateway that name different
endpoints never exchange a request. Only the gateway reads the optional
bearer; URL, method, unnamed account, custodied header names and credential
fence must match. Never redirect or fall back. Plain HTTP requires a numeric
loopback or private address literal, named by the operator; every other
destination requires publicly trusted HTTPS. With no stored bearer the
gateway drops the custodied credential entry and relays the request without
one, under the same pin and fence checks; storing or removing the bearer
moves the fence. Response bodies and credential fields
do not appear in diagnostics.

A custodied placeholder that reaches a direct exchange is refused unsent,
so a route can never send one
to a provider, and the placeholder carries only the account reference and
non-secret fence digests. The repository-only dial override that maps a
pinned origin to a loopback fixture is absent from product builds.

Generation lookups expose no bearer. Built-in bearer resolution requires the
integration's concrete request type, which only crate-internal code can
build, and a matching provider, origin, reference, source authority and
admitted generation. The supported facade exposes no raw-text accessor.
Copying identical key bytes between slots does not merge authority.

### 3.5 Credentials never reach a prompt or a hook

Do not expose credentials in prompt, metadata, hook, result, checkpoint
or observation. Hooks start cleared with only admitted nonsecret
environment and tree context. Code Mode cells hold no tool, store,
provider or credential authority; only validated nested calls return
through the host (chapter 01 §9.1). A Custom model cannot borrow native
enrollment by copying its strings (chapter 01 §6.6). Snapshot secret
exclusion is not a
promise against arbitrary data a shell writes.

### 3.6 Login surfaces

Login/logout/refresh/key edits are explicit operator actions, never
agent requests. The gateway owns a cancellable opaque pending authority; only
the initiating caller gets the pinned challenge. A product host relays logins
for its users under the `login` scope alone (chapter 02 §4.7) and is one
caller, so it answers only the initiating request with the challenge and
authenticates the attempt it hands out for that user, under a key derived
from its caller key and held in memory alone. An attempt survives its
connection, not a change of that key. The host MUST NOT store or log the
challenge, the attempt or pasted input. To know one login from another it keeps
the SHA-256 hash of the attempt until that login is over. The hash is not the
attempt: that is a random UUID, so nobody finds it from the hash, and the hash
polls, completes and cancels nothing. The host tells every connected device
which account was logged in, also when the outcome is unknown or the gateway
tells it nothing of the login any more, and the gateway audits the account, the
caller and the end. No agent tool or `plak` command reaches a login. Validate input without consuming
or exchanging it; check consent, deadline and CAS again at completion.
Classify failure at the real effect boundary, not by wording.

Native browser login uses revision-pinned PKCE S256, exact redirect
origin/authority/path/query and constant-time state. The gateway refuses a
login that would complete through a local loopback callback. Claude state is independent of verifier, which stays out of auth
URL. Pasted input is bounded/zeroized, echo disabled with cooked signals,
and terminal flags restored on every exit. Codex remote is pinned
device-code with server verifier checked against S256; secret codes/
verifiers are never logged/stored. Show one-time user code only to the
initiator; cancellation before approval writes no credential.

An MCP HTTP credential goes only to its configured endpoint URL; the client
runs no authorization discovery and follows no redirect. Plak runs no MCP
OAuth login (chapter 02 §2.3).

Imported direct API state keeps its exact credential binding; no silent
credential replacement or replay.

## 4. Effects and authority

### 4.1 One effect, one operation

Commit a started row for each mutating tool invocation before dispatch.
A crash between that row and its result leaves the invocation interrupted:
it may have acted, the model and operator are told so, and nothing replays
it (chapter 01 §5.5). Approval is exact request/policy/environment/operation
bound. Tree seal and adoption also require scoped evidence, not log-based
inference.

### 4.2 Observations are not authority

One authoritative terminal result per turn, committed by the store's single
writer: the `Line` Durable Object or the one native process that owns the
SQLite file. SHM, logs, events, telemetry, display and provider attribution
are not recovery or approval authority. Verify version, line/head and content
on open; refusal writes nothing.
Product extensions, product read models and queue views grant no runtime
mutation. Restored queues pause; live dequeue is atomic/serial.
Imported conversation is new construction, not runtime recovery or
session/credential overwrite. Verify canonical bytes and exact supported
binding; carry clears obsolete execution grants. Unsupported runtime
schema does not authorize migration. Serialize record writers without
granting projections authority. Advisory provenance never restores
provider-native authority; only exact replay envelopes do.

SQLite SHM is temporary coordination, not persistent session authority. Ordinary
unsupported-runtime inspection preserves database and WAL bytes while allowing
temporary SHM updates during read-only database access.
The same-key binding preflight uses those read-only snapshots, never runtime,
runner or credential authority. It reports release-owned executable compatibility
and inactive lineage separately; an MCP contract remains externally owned and
unaffected rather than being upgraded or guessed from its name. Upgrade
and rollback refusal is described in chapter 02 §4.6. Shell filesystem observations
are not persisted as machine-specific executor identity inputs (chapter 01 §5).
Within one runtime enrollment, each spawn revalidates the same canonical target,
regular-file kind and executable mode. Existing exact route/auth
checks do not change.

Expose prior provider provenance only from durable evidence joined to
the exact retained assistant ID and matching dispatch plan, account,
configuration and credential authority. Stable descriptor semantics
are not fresh plan authority. Missing, ambiguous, imported or cross-
binding evidence is omitted; a generation change does not forge lineage.

### 4.3 Spend authority is separate and explicit

A key, env, plan or approval alone never dispatches paid platform work.

Hosted retrieval and image generation are template-granted side requests
on the exact session route/credential, bounded by the enrolled request
and retry budget. Codex/SuperGrok side calls spend inference permits.
OpenRouter search can bill even on a free model. Image generation is
single-dispatch after possible acceptance, never crash replay. The template's
`tools` list grants optional tools. The line binds them against its route and
line tools (chapter 07 §3.5).

### 4.4 Configuration and workspace text are data

Compile strict bounded data deterministically, then revalidate exact
scope/capacity evidence and full prepared projection before dispatch.
Caller input envelope changes capacity only, not route, effects, output
or spend authority. Explicit trusted config/on_mint can grant actual
execution; merely discovering a repo overlay cannot. Instructions and
skills follow bounded path/ordering rules, never mint tools, approvals,
routes, secrets or workspace exceptions beyond §2.1.

`AGENTS.md` files and Agent Skills (`.agents/skills/<name>/SKILL.md` in the
workspace and under `~/.agents/skills`) are model-visible instructions, not
configuration: they
carry no authority, credential or tool grant, and the workspace's own files
are read at construction without a trust step. A session keeps the instruction
bytes it was compiled with across exact reopen. Only a new
session or a fork the user asks for (each recompiling for its target) reads them again, so an
`AGENTS.md` the agent itself edited reaches model instructions no sooner than a
new session started in that directory would, and the transcript names every
file a fork re-read. A fork a crash interrupted is either published (its feed
record names the successor, projected without a second read) or withdrawn at
reopen with a notice to run it again; reopening never re-reads them on its
own. The skills listing (each skill's name, description and path) follows the
same rule; a skill's body is not frozen: the model reads it from disk with the
read tool when it is used, so its current bytes are what the model sees. Nothing in `SKILL.md` grants a tool, an authority or a
permission: Claude Code front matter such as `allowed-tools` is ignored.

### 4.5 Installed-build inspection and private carry files

Product-owned read-only inspection proves no runtime admission. Carry
files are private, bounded portability input, never direct mutable state
or credential/dispatch authority.

## 5. Redaction

Protect actual credentials structurally: nonserializing redacted secret
types, zeroization, safe typed errors, no auth or secret values in
logs, storage, prompts, audit, model observations or usage. Audit records
safe exact account/action and categorical outcomes; configuration,
workspace and Changes refusals never echo values, cursors or raw Git
stderr. Process and terminal diagnostics are not payload sinks. Named
interpreter state is private runtime data, not credential custody or
part of observation text. Never log raw workspace or capture bytes.

Display minimization covers tool arguments/results and subjects/details,
process commands/output, notices, views and carry/import, not canonical
history. Redact live and imported observations under the same bounds,
preserving only authorized content; one-line subjects and whole-line
process tails. Large detail windows withhold a trailing margin rather than
reveal a cut credential. Bounded JSON parsing keeps key-scope redaction
even for large results. Untrusted bytes can still contain unknown secrets.

The host exposes only tool data already in the attached
session's canonical history or its own retained transcript rows, or in the
canonical history of a child node of the attached session's agent tree (shared
by its fork and rebind lineage). A call detail (spec 02
§4.3) is read by call id from the attached session's committed canonical
history, or else from that session's own transcript row for the id, redacted
again and clipped. A request that names a child agent id
reads only that non-root node's own bound session, never a row of the attached
session; the tree root, an unknown node and a node without a bound session are
refused. A call id from any other session is refused rather than looked up
elsewhere. The canonical read redacts before it clips, over a window of its
bound plus a margin: when the source runs past the window, the last margin of
the redacted text is held back as well, so a credential cut by the window is
never returned in part unless it is longer than the margin. Result parts past
the window are not concatenated. The bounds live in
`crates/plakous/src/sessions/call_detail.rs` and
`crates/hosting/plakd-core/src/hosted/cloud/call_detail.rs`.
An agent transcript (spec 03 §16) shows only a non-root node of the attached
session's tree, read from that node's own bound session; its tool rows carry the
already-redacted observations of committed calls, and their subject and detail
pass the same redaction and bounds as live rows. A history read redacts only a
bounded window of any one argument or result string and, past the size it
observes exactly, holds back the redacted window's last margin as the
call-detail read does, so a credential cut by the window is not shown in part.
A JSON result past that size is parsed with each string leaf and key cut to the
window as it is read, so the JSON key rule still redacts every leaf under a
credential-named key. The window, margin and size live in
`crates/core/agent/src/runtime/observation/mod.rs`.

Use the ordered text redactor (including unterminated private keys,
credential headers/tokens, URLs and assignments); keep syntax/quotes
around the marker. JSON preserves layout and redacts every string/number
leaf under a credential-named original key, at any depth; booleans/null
remain. Redact other strings and keys as text; discard later key collisions.
Keep safe usage prose/fields. Redaction followed by bounding is a fixed
point: move any cut that would make a new match. Reapplying to imported/
stored rows is a no-op; no exhaustive/adversarial guarantee.

A command in a machine's process list is an outline that shows words by their
shape (`crates/core/model/src/redaction/command.rs`); it does not look for
secrets. It shows the name of each program, the name of a variable set before
it, up to two plain words after a program on a short list of known ones, and
the names of options. Every other word and every attached value is `…`. A plain
word has only lower-case letters, `-` and `:`. A `;`, `|`, `&` or line end
starts the next program, and so does a wrapper such as `timeout` if a known
program follows it. Nothing after the first redirection, here-document, quoted
script, escape, substitution or comment is read, nor anything after the word
`case` or after a word with an unclosed `[`, such as `[[`: there `|`, `&` and
line ends may separate no commands. A command run without a shell is read by
its real arguments.

A value of such a shape still shows: a plain word after a known program, as in
`docker login hunter`; one written like an option, such as `--hunter`, or the
first letter of one that starts with `-`; and what a shell would run as a
program, such as the text after an unquoted `&` in an address.
Program names and words also pass the redactor above. The daemon makes the
outline, so the full command does not leave it for this list; the session's own
Activity view has it.

Explicit private wire capture is separate from normal telemetry and grant no transcript, dispatch or qualification
authority. See chapter 05 for capture scope, safe extraction and retention.

## 6. Panics

No production unwrap/expect for I/O, parsing, locks or external input.
Only demonstrated programmer invariants may panic, with a one-line
reason it cannot happen on valid input. Contain dependency panics
stage by stage at finalization; preserve earlier failures and continue
remaining cleanup. Never report failed cleanup as joined success.

## 7. Unsafe code and supply chain

In-tree Rust forbids unsafe; vendor types, not upstream remote execution.
Locked audited dependencies and sanitized fixtures only. JJ mutation
takes a per-repository Plak lock outside the tree mutex; canceling a waiter
does not stop a started step before its deadline. Code Mode engines run
in process under heap, fuel, recursion and output bounds, not an OS sandbox
(chapter 01 §9.1).
Python has no real files, env, imports, OS entropy or sleep; virtual path,
clock and seeded randomness are not host capabilities. No pre-run type
checker. Nested tools remain subject to core admission.

## 8. Reporting a vulnerability

Fix the current release and default branch, not unsupported older
releases. Report privately to the maintainer; no public exploit, key,
private data or unsanitized log. Rotate/revoke exposed credentials at the
issuer first; deleting local state is not revocation.

## 9. Residual risk

Explicitly document residual authority and qualify only the evidence
actually tested. Same-user shell/native access is not contained. Fetch
can disclose data via public URLs; no private-network guarantee applies
to operator-configured MCP endpoint URLs. A client accepts a login link only
at the provider's own pinned page, but a compromised host with the `login`
scope can start its own login there, show that link and complete it with the
code the user pastes: its tokens then belong to whoever controls the host.
A stolen device token, or an agent that reads one, can log its own provider
account into a vacant slot; the notice and the audit show it. Model results and tool output
can carry sensitive data beyond the redactor's known patterns.

### Store ownership trust boundary

A session store has one writer by construction. A second native process
opening an owned SQLite store receives typed `Ownership`; it never takes over.
`Busy` is lock contention.
Same-UID processes that bypass the store's lock, duplicated homes and copied
store files are outside the protection boundary.

Credential clocks use system time in supported builds, not review dates.
Test clock seams are absent from default, release and maintainer and
confer no embedder authority. No shipped client or terminal appearance
config; host authorization, jobs and native secret-input restoration
remain server-owned.
