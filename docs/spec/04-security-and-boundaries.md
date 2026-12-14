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
Hosted construction is sealed to production and the private repository
test kit; test registrations grant no supported auth/rebind override.
Provider decoders enforce independent wire, event and retained-payload
bounds without partial canonical acceptance. Responses counts terminal
events; Chat counts wire comments. Neither capacity nor continuation
relaxes validation/cancellation/deadline. A typed Responses
`end_turn: false` commits the accepted intermediate round/usage and
continues the same bounded turn; it does not grant tools or authorize
server-pause reuse. Prepared execution revisions must match before
preflight; this guard does not itself change exact reopen.

### 1.1 Shells are the widest boundary

Read-only/execute tiers fence dedicated writes, not shells. Forking
separates checkouts by convention; isolation requires a VM or container.
Occupancy admits only enrolled process presentations and canonical plans;
lowering (including Grok todo_write) grants no new effect/child authority.
Root-only SDK and unenrolled TaskOutput are not child capabilities.
Changed occupancy or native-exec identity requires carry, not exact reopen.

MCP stdio starts host-authority services from frozen operator argv and
curated environment; the advertised workspace is only a hint. Resolve
named secrets at spawn; missing required local secrets refuse at bind.
HTTP uses only the frozen HTTPS or literal-loopback URL with no proxy
or redirects; model destination policy does not cover operator URLs.
Secret headers stay in the transport, not metadata or diagnostics.
MCP routing headers cannot replace configured credentials or change the
destination. An expired session cannot authorize replay.

Freeze listings and closed lowered schemas at bind; later listing changes
do not grant tools, and mismatched live definitions or invalid arguments
refuse unsent. Every MCP tool is mutating and dispatch is exclusive per
server regardless of annotations. Write ahead; possibly acted calls are unknown and not
replayed. Results carry the untrusted-data label and no stderr. Resources
require the opt-in tool and their URIs are passed to the server, never
read locally. Only the operator can expand prompts: one labeled user
message, never assistant history. No sampling or elicitation authority.

Provider terminal refusal may discard provisional text, reasoning and
requested client tools without synthetic outcomes. It cannot erase
pending or executed effects, earlier history or hosted reconciliation.

## 2. Enforced versus convention

### 2.1 File tools are path-contained

Construction canonicalizes root and absolute cwd and verifies containment.
Tool arguments first become relative suffixes: absolute paths require the
canonical root as a lexical prefix; parent/root/prefix components refuse.
Check canonical resolution beneath the root, including the nearest existing
write parent. Linux opens descriptor-relative beneath the root, refusing
links; macOS walks no-follow components and rejects cross-device traversal.
Lexical policy alone is not race-free. A linked parent is a pre-effect
`SymlinkEscape`, not absent; a file parent is pre-effect
`NotADirectory` ("a parent component is not a directory"). Process cwd
rechecks parents and canonical containment, not later shell access.

Read and mutation preflight accept only regular files via nonblocking
checked opens; query roots may also be directories. Search context rereads
use the same backend. Agent listing/search walks are bounded, counting
ignored/unreadable/admin entries and excluding case-insensitive Git/JJ
administration; no global or parent ignore authority. Edit batches preflight
all entries and commit with content/absence comparisons. Refuse .git/.jj
components for edit_files, not .plak. Case/Unicode entry aliases refuse
before publication; replacement breaks hardlinks rather than editing
shared inodes.

Operator Files/Changes are narrower: saved-workspace only, no exceptions,
absolute/traversing/bad UTF-8/NUL/admin requests or link traversal. Skip
bad UTF-8 result names with a count. Protect the product home and resolved
XDG Plak state in both overlap directions on the execution machine, even
for local unrestricted roots; Changes also checks Git/common directories.
An identical spelling on another machine confers nothing. Use bounded,
cancelable work including workspace resolution; audit only validated
session/node ids, never paths, content or tokens. Changes is a separate
fixed-query executor (§2.6).

**Job output.** Text read/search only, for the exact spelling issued to
the same session and branch in this process. Other job-prefix paths
refuse before I/O: issued by an earlier process or another agent and
cannot be read with this tool. Never persist or reissue admission.
Other spellings use ordinary containment. Both platforms open from the
retained private jobs-root descriptor without links/blocking and recheck
ownership, single-link regular kind and original inode per slice. Missing
or evicted, linked, replaced and nonprivate errors remain typed.
Stream bounded pages/lines; don't claim completeness past the bound,
or report cut UTF-8 tails as invalid. Search matches across slices with
bounded context/rows; invalid UTF-8 uses replacement, found NUL withdraws
matches, and context-only NUL omits that row. No listing or edit identity.

**Skills.** The user skill root existing at construction/attach is fixed;
exact reopen needs the frozen listing or Skill tool, and fork/rebind
keep source enablement. Remote reads use the runner's home/root, never
host fallback. Project skills use ordinary paths and discovery rejects
escaping roots and internal links. User reads require an absolute below-root
path with no dot/parent components; check containment and regular-file
kind before/after nonblocking no-follow opens. In-root links are allowed;
the separate check/open is not race-free. Use normal bounds and fence each
remote slice and page by identity/size/mtime; no partial changed page.
Cancellation/Stop need not await a stalled peer. No search, list, write or
write-authorizing observation; the listing advertises readable paths.

### 2.2 Shells are not constrained

Arbitrary argv always requests destructive and network-capable authority.
Start with empty env and frozen noncredential delegations; nonempty
delegated PATH/HOME override captured defaults. Use a physical nonroot
HOME, not durable descriptor material; basename lookup uses only absolute
PATH entries. Literal process_session_exec preserves argv/stdin and
explicit open stdin, never inserts a shell. JJ copies enforce an upward
repo discovery ceiling even for absolute Git and env-aware gix; restore it
after profiles and override service env. Explicit or hostile access is outside it.

Operator PTYs use the runner account's validated interactive shell and
curated runner environment, never browser command/vars or host credentials.
Startup roots do not constrain subsequent commands. See §2.9 for cleanup.

Own each process group through pipe join and bounded TERM/KILL, never signal
after reaping its leader. Leader exit alone does not settle live members:
positive evidence promotes leftovers; incomplete/unknown scans do not
prove absence or promotion. Zombies do not count. Complete independent
absence scans must be fresh to the ownership/termination phase.
Procfs visibility limits and escaped descendants are residual risks.
Joined leaders without proven cleanup transfer to a reaper. Stop, release,
attempt end and hard cap terminate the group. Ordinary tool PTYs ignore
HUP for joined leftovers; macOS may revoke output after leader exit.
Host loss relinquishes leftovers, never signals stored PIDs. Only explicit
`plakd run --leave-jobs-running` releases them alive with unowned drains
and no future cleanup promise. Process-group cleanup is not containment.

### 2.3 What the containment descriptor says

`Host` is the only execution class. Files use Linux descriptor containment
or checked host policy on macOS; processes and network inherit executor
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
approval. Credentials are private plaintext, not an OS keychain. Native
code, a malicious same-UID writer and coherent whole-home/VM restore are
outside the protection boundary.

### 2.6 plakd's own git steps

Operator Changes is not the occupancy query executor or a supported
operator execution seam. Use fixed read-only commands against a captured
canonical repository; revalidate protected roots, repo metadata, HEAD,
index, modes and worktree identity. No client path/argv/revision authority.
Changing inputs conflict; internal overflow refuses, never presents clean.
Encoded runner status and bounded client projection are independent; report
omissions. Diff bounds every source including unmerged stages and binary
output. Resolve canonical Git outside workspace/repo using absolute PATH.
Require Git 2.44+ and successful empty-tree/no-lazy-fetch fixture probes;
unsupported build or runner refuses. The disposable probe does not affect
the caller's repo. Empty environment, sanitized PATH, and fixed read-only
settings disable external config/hooks/diff, prompts/credentials, network,
index refresh and submodules. Untracked entries are listed, not diffed.
Noncolocated JJ is unsupported; colocated is labeled Git. Stream bounded
pipes, kill on limit/cancel/drop, and never signal a reaped leader's group.

Product Git mutations strip inherited relocation/config/identity controls,
disable hooks, prompts and fsmonitor and use private operation scratch.
Adopt disables external diff/textconv. Filter preflight checks common,
configured, index, HEAD, candidate and tracked/nonignored worktree
attributes before effects, including system/global attributes for their
drivers. Refuse attr.tree, unreadable sources or exhausted bounds.
Dirt/divergence checks effective worktree/index, not committed trees,
and refuses repo drivers. Never recurse into submodules or ignored-only
trees. Keep tree-scoped markers/pins until their recorded removal;
automatic cleanup retains unadopted work, explicit discard relinquishes
it. Recover unrecorded same-id copy/branch/registration before mint.

JJ workspace operations run the `jj` CLI under the same bounds (chapter 03
§6.2): neutral Git environment, no user or repository JJ configuration,
pager, fsmonitor or signing, private scratch and a process-group kill at the
deadline. Provenance refs use Plak's own Git steps above.
An unreadable object or an inconclusive ancestry query is a refusal, not
evidence that an object or dependency is absent.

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

### 2.8 plakd-run network fetch

`fetch_url` alone chooses the destination from model input. Admit only
public resolved addresses and verify the actual connect address on every
hop. Refuse local/metadata names, credentials and HTTPS downgrade; no cookies,
proxy credentials or auth. A refusal names the host and refused class,
never the resolved addresses. Bound redirects, bytes, parsing and duration;
never follow links from the fetched page. Result text is labeled untrusted data. Public URLs can still disclose
anything put in their path or query.

A hosted line fetches over the isolate's own Fetch, which reports no connect
address. The pack refuses local and metadata names and every non-public
literal address on each hop, redirects included, and the outbound refuses
names that resolve to non-public addresses: Cloudflare's Fetch, and the
self-hosted host's `internet` service, which allows `public` only
(`deploy/cloudflare/host/local/plak-local.capnp`). That outbound reaches no
service binding and never carries the gateway key. The Cloudflare deployment
sets `global_fetch_strictly_public`, so a URL on the deployment's own zone
enters through Cloudflare's front door under the zone's Access and security
settings; without it Fetch would reach that zone's origin behind them.

### 2.9 Runners

The native host does not listen publicly for runners. Over SSH the host
dials the runner. Use a known immutable host key,
fixed strict noninteractive argv and a validated configured destination
and stable executable. No forwarding, sent environment, local/remote
command override, shared master, tty or prompts. Shell authority is the
runner user's. Private same-UID daemon socket and lifetime lock prevent
peer spoofing/replacing a live socket. Stdio is just a bridge.

For edge transport the runner uplink and native host both open outbound
WSS to the machine's relay. Ingress authenticates and scopes each role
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

The uplink never answers or generates host frames. Idle carrier probes
use hibernation auto-response and confer no application or owner
liveness. Runner protocol v10 separates active-link liveness from explicit
owner renewal (chapter 01 §8.4). Link loss discards link queues and
credits; reconnect authenticates and binds anew, using existing exact
runner-instance and owner-fenced reconciliation. Raw streams and input
do not replay. A failed edge link never falls back to SSH.

Pair on the runner protocol version and pin the runner key and machine
identity after runner consent for the home ID; the source revision and
flavor are audit evidence only and authorize nothing. A runner on another
protocol version does not pair. Unpaired work refuses unsent; Lines/Ping
inspection never dispatches and sees only own host's redacted lines,
except runner-home inspection across hosts.
Unpair requires terminal job evidence and doesn't edit runner consent.
Home-local is only its own home, process-only, without pairing, service
spawn, credential or delegated-env fields; SSH never reaches it. Use
the captured host process paths/PATH there and runner env (chapter 07 §3.7)
for machine daemons. No secret value crosses. Runner stdio resolves named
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
Serving hosts share runner custody; standalone composition requires it
exclusively and refuses before dialing a competing host.

Host ID names the home; instance names the current custodian. On the
hosted host each line object and each tree object is its own instance
of the same home: a line instance holds only its line and a tree instance
issues only tree steps (chapter 01 §8.4). Hosted objects reach runners
only through the edge carrier via the machine's runner-link object, as
endpoint peers with the hosted endpoint key; the runner-link Worker's
bindings hold no endpoint key, job or lease. The hosted object runs the
same pinned carrier itself; its private endpoint key is a Worker secret.
Each binding object opens its own channel: the relay asks the runner's
primary leg to dial a channel leg and pairs only that leg with the
object's leg, under the same per-leg bounds; a channel that overruns
them, or fails authentication, closes without affecting other channels.
A Home saves a hosted pin only after such a channel proves the runner
key, machine and protocol version and the runner admits the bound home. Only the
actual L0 lease owner can mint authority, not anyone who knows the owner.
Fence effects, controls, key answers/transfers and acknowledgements by
exact holder/key instance. Durable runner owner floors precede acceptance.
Same-UID processes and duplicated homes are outside that fence's protection.
Transfer or lease lapse stops unpromoted work, reporting bounded evidence,
not terminal events; promoted work survives. Reopen settles unanswered calls
once. Transient loss within lease revokes nothing. Embedded open refuses
daemon-held live lines including held children before recovery. Obsolete
protocols inspect only; unknown jobs are not transferred or adopted.
Probe before starting; ambiguous supervisor result is not permission to start.

Paired qualification is same-protocol, ownerless, read-only BuildRead with
verified digest; allowed workspace/skill/config inspection only. No lines,
control/stream, owner registration, sweep or durable records. Unpaired
inspection is separate. Only normal Bind admits host-scoped exact OwnerFloors
and owner-bound JobTerminals, including floor-only cases, not adoption or
consumption. Incomplete or mismatched proof cannot settle source jobs.

Versioned retention is separate from native authority. Both peers verify
UID and safe socket/parents; original authorizes only the exact owner CAS,
not Bind assertions. Persist its accepted floor and irreversible
retention-only native ban before ack. Lost ack recovers the exact intent,
not a foreign witness. No lease expiry, restart or downgrade revokes the
ban. Never adopt PIDs or open foreign stores. Bare refusal/missing socket
is transient: instance/inode change or a proven-free process lock is
required for loss. Preserve known terminal facts and immutable producers.

Operator terminals have memory-only host/state/principal/generation
namespaces, not jobs or agent authority. Reserve before spawn; retry
recovers only the same id/digest and runner instance. Missing receipts
never replay. Reconcile same-instance inventory before new input/reclaim;
another generation cleans up old pins, never adopts. Cleanup-only close
requires exact reconciled identity and superseded scope. Closed scopes
cannot be reopened by stale renewal. Principal/connection/generation
consent is separate from credentials/config. Byte, queue and credit
limits reject before enqueue; batch validates every grant. Input ack
proves admission, not execution; reconnect never replays input. Raw
terminal bytes are not logged, spooled or projected to agents. Awake
idle/detach/namespace deadlines and quotas are runner-enforced, with
host-wide principal quotas; bounded receipt exhaustion never blocks
inventory or normal bind.

Live isolation probe must agree with a fresh child and both kernel identities;
incomplete can retry, complete mismatch disables. Close/expiry hang up
the master and escalate on each freshly scanned and rechecked session group.
An uncertain group does not suppress other proven signals. Hold the
unreaped anchor until final signal and refuse reuse; Darwin's child handle
can anchor an unobserved leader, never prove live membership, while Linux
requires scan identity and valid wait status. EOF is a trigger, not proof.
Skip remaining escalation only after two fresh empty scans and matching
exited-leader checks, neither counting as post-reap proof. Require two
complete post-reap absence scans in a separate window. Escape, ambiguous
signal or incomplete proof stays termination-unknown, retaining pins.
Re-proof never signals remembered pids. A bounded orderly shutdown may
leave unknown work; a termination signal or host upgrade does not join it.

Only proven absence is Exited. Unknown keeps a bounded last-observed
live set (including tracked escapees). Close and periodic retries can
re-prove absence on the old session and tracked pid/start identities;
after reaping they cannot signal those identities. Expired/closed
namespaces still permit that resolution. Explicit acknowledgement of unreachable
or unknown work is Lost, releases pins/quota, and proves no death. Require
continuous observed unbound time or positively removed nonlocal runner
for unreachable same-instance pins; rebind resets evidence and inventory
restores pins. Host-only loss discovers survivors; runner-only loss retains
host-known pins. Combined loss is unlocalized unknown, not automatic
adoption, cleanup, or a global first-use barrier. Escaped work is residual.

### 2.10 The web endpoint

The native host serves an owned private Unix socket through Tailscale Serve,
not Funnel or public TCP. The hosted host follows §2.12 instead of the
Serve, forwarded-login and cookie rules below; its consent, capability
and bounding rules are the same. Trust one forwarded login only on that socket,
after Serve replacement, and require the exact home allowlist, forwarded
HTTPS authority and localhost Host. Refuse absent/duplicate/local
forwarded source. Tag the serving node: its own traffic then lacks
identity, especially where userspace networking hides local addresses.
A tag is not a login. A separate maintainer/test loopback mode
ignores headers and trusts all local uids as its explicit dev login.

Serving cookie is host-only, Secure, HttpOnly and Strict, HMAC-bound
to login/origin/expiry; upgrades require valid cookie and exact Origin.
Only GET/HEAD, no CORS or HTTP mutation; wire intents enforce roles.
No framing. Tailnet nodes can be same-site; Origin, not SameSite,
blocks other pages. Cookies are not port-scoped, revocation needs key
rotation, and already-open sockets survive cookie expiry/allow edits.
An allowed program or compromised tailnet/IdP acts as the serving user.

Capability switches are home-only startup facts, default off; writes
require matching reads. File and terminal grants are independent.
Same-user sockets have separate trust but the same validation, consent
and quotas (§4.7). Console reads are attachment-free observations; deny
before selector/provider reads. Preserve no-follow bounded home-only
definitions, withheld hook/env values and exact IDs, not client paths.
Config grants deferred execution; credential grants change this home's
account. Console may not edit web, runner/MCP infrastructure, trust or
arbitrary destinations. No remote face can claim local-only operations.
Private login challenges reach only the confirmed initiating connection;
no credential or challenge in unsolicited or model-visible output.

Consent is single-use, expiring and exact action/principal/connection/
generation-bound. It is not proof of a human or protection from admitted
scripts/stolen cookies; admission refusal preserves it and quotas.
Use enrolled attempt quotas for pending logins, not mutation locks.
For console-enabled UI require enforced CSP: same-origin connect,
Trusted Types, no inline/eval, framing, objects, base URL, nonce or
strict-dynamic; script sources are self, hashes or none. Report-only policy
doesn't count. Only terminal grants WASM evaluation. Reload revalidates
and preserves the last valid immutable UI on failure.

Picker reads grant no execution/trust or owner. Revalidate placement at
commit; remote spellings are not local paths; replay reads committed facts
before resolving runner/config. Draft reservations are host-wide and
bounded; remember durable acceptance separately from wire delivery.
No TTL/LRU eviction of admitted IDs; capacity refuses. A new generation
means unknown reconciliation, never resubmit; IDs are not export history.
Exact account remedies never switch credentials. Session/directory
access is the serving user's, including all saved sessions, with no
project trust grant. Stop is per served session, independent of attachment.
Allow one stop at a time per connection; log its face and login.
Never open dormant work just to stop it or seize another holder.
Maintain residency and target through detach/successor until reply;
unsettled runner termination is not stopped. CLI mutations go through
the host if held; only proven absence permits lease-fenced offline
fallback, not handshake failure or an uncertain reply.

Bound connections, upgrades, frame bytes and outbound queues, dropping
slow peers. Auth refusals are uniform except unsupported method; log
categories, never cookies/keys, frame bodies, raw workspace bytes or
terminal content. Process display follows §5.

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
Remote admin may log in a vacant slot or re-login the same provider
account only. Non-vacant unreadable state is not vacant. Pin the account
at start, compare under store lock and fence at completion; a replacement
returns local_admin_required without writing. Pending attempts bind both
principal and account. List/status are scope-filtered; self-disable
requires matching scope.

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

### 2.12 The hosted host (preview)

Cloudflare is in the trusted computing base of the hosted host (chapter 02
§4.8): it runs the host code and can exercise the home's authority over
its lines, runners and gateway caller key.

**Browser ingress.** A Cloudflare Access application guards the hosted
hostname. The Worker verifies the Access assertion on every request,
including the WebSocket upgrade: signature against the team keys,
audience, issuer and expiry. It requires the exact configured Origin on
upgrades, discards client-supplied identity headers and passes the verified
principal and expiry to the home object as call arguments. The home object
admits only allowlisted principals and closes a socket when its verified
expiry passes. The host sets no cookie of its own. Objects are reachable
only through the Worker's bindings. The browser application serves
GET/HEAD, the upgrade and the same-Origin writes of chapter 02 §4.5; CSP,
framing, CORS and consent rules are those of §2.10. An allowlisted
principal may read the names of directories inside a paired runner's
consent roots (chapter 02 §4.5). That read reaches no file content, no
path outside the roots and nothing through a link, and grants no
workspace: creation still validates the chosen path on the runner. The web static build is an operator-supplied artifact deployed
with the Worker, never checked into the repository. A preview deployment
may name one Access service token as a browser principal for a scripted
client and may stage a runner pin without pairing proof through the admin
route; production configuration refuses both.

**Admin ingress.** The admin route is home-owner authority, equivalent to
editing the native home configuration, including the web allowlist and
runner pins. It requires an Access service token issued only to the home
owner, with its own audience, distinct from browser, runner and uplink
credentials; browser sessions cannot reach it. It serves `GET` and `PUT`
of the hosted settings document, where `PUT` is compare-and-set on the
settings revision, `POST` of an explicit runner pair or unpair, `GET` of the
home's diagnostics, `GET` of a session's export document and `POST` of an
import. An export document holds the session's whole root conversation and
named state; it is as sensitive as the session, and `plak export` writes it
`0600` and never over an existing file. Import grants nothing a creation
would not: the runner, machine pin and workspace check of a new session
apply, and the history is admitted only by the seed commitment.

**Secrets.** The gateway caller key, hosted endpoint private keys and
Access credentials are per-deployment Worker secrets, distinct per role.
They never enter object storage, logs, wire frames, model input or the
repository, and never cross the runner channel. No provider credential or
refresh token reaches the hosted host (§3.1). Line objects reach the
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

Named subscription slots instead use
`$XDG_STATE_HOME/plak/subscriptions/accounts/<claude|codex|grok>/<name>/`.
The directory is the account's lifecycle identity; no registry or tombstone is
added. Its `credential.json`, `login-host`, `compatibility/` and `catalog/` stay
inside that private directory. The compatibility lock is the sole account writer
exclusion and its parent is distinct from the credential-store directory:
compatibility → credential-store directory → execution → record. No lifecycle
lock or recursive compatibility acquisition is added; default paths and their
shared compatibility serialization are unchanged.

Explicit login creates a missing named directory before capturing pending
authority. Abandoned creation cleanup checks the original directory device/inode,
absence of a record/recovery operation, and unchanged owned consent under the
compatibility lock. A later writer, pre-existing or recreated directory is not
deleted. Removing a signed-out named slot uses the same authority, verifies its
token-free state, renames it to a unique hidden trash sibling, syncs the parent,
then deletes trash. Busy writers and credential-bearing slots refuse. Old pending
writers verify their retained path authority and cannot publish after this rename.
Bare defaults cannot be removed. Named credential slot tokens derive from the
validated name, so copying a record between names refuses as foreign.

One login per machine is required; credential directories must not be copied
across hosts.

Gateway snapshots are account/slot-bound nonsecret catalog evidence, not
credentials or authority. Default API keys prefer the resolver's environment,
then its default home file; malformed/empty override refuses and blocks
set/clear, not silently fallback. No dotenv; no key argv. Named API keys
use only their exact named shelf, without environment/default fallback.
Diagnostics expose only the source or short fingerprint, never a provider
label or key fragment; OAuth labels are not inferred offline.

Named, runner and web-cookie shelves are disjoint. Config contains
references, never values; a trusted project supplies no secrets. Masked
set and names-only list are local operator actions. Runner names resolve at
spawn in its own shelf, not the host shelf. Cookie key is private random
state created exclusively, used only for endpoint cookies and never
carried; rotation invalidates all cookies. MCP servers authenticate only
with named secrets read at connect; their values never enter config,
definition digests, frozen tool records or logs. Optional log targets are
verified owned regular no-follow opens; unsafe targets degrade logging.

### 3.2 Permissions are verified, not merely set

Open explicit paths, no ambient search. Check owned private directories
and owner-readable, owner-only single-link regular files before reading;
verify the opened identity through retained no-follow handles. Subscription
metadata retains file/parent identity, including at publication. Writes
are private (0700 directories, 0600 files) and atomic; unsupported
ownership, type, links, permissions or changed identity refuse. Use
zeroizing secret buffers, without serialization, Debug or unbounded input.

### 3.3 Refresh is claim-based and crash-safe

Bounded sweeps remove only aged owned private staging files, not published
names, following no links or data; exclusive publication can prove no
writer instead of age. Sweep failure does not block publication.
Inspect the current fence and Ready verdict together under shared lock;
return no secret or dispatch authority. Inactive profiles cannot lease.
Peer contention stays retryable local Busy, not unsafe storage or provider
failure. Reread under fence; changed login selection forbids borrowing
the new grant. Readers don't wait for the network round trip.

Persist next-generation Unknown and mint a consuming exclusive claim
before sending. Only a started claim reaches the wire. Proven unsent
restores at a new generation; possible send stays Unknown without
replay. Clean complete same-account Ready and matching generation/lock
are required to finish. Generic CAS cannot clear quarantine. Unknown plus
live execution lock reads refreshing; only unowned is quarantined.
Admission may wait boundedly then refuse; stale/dropped owners never
restore by fiat. SuperGrok's documented retryable unknown uses a new
claim, not ambiguous POST replay; Codex/Claude require new login.
MCP definite invalid_grant retires; ambiguity quarantines, and a new
refresh token is committed in the claimed generation before reuse.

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

Replay is exact account/model/configuration/behavior. Messages stable
semantic identity is not freshness authority; Responses opaque items
retain producing account across artifact reset, fork and import.
Accountless/unknown codec is unusable. Per-response/artifact caps do not
cap accumulated history or authorize dropping replay; validate the entire
prefix. Only the current exact artifact authorizes continuation.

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
admitted response, under both original binding and current caller
checks (Section 2.11). It acquires no provider credentials; a generation
refresh does not replace that admission. An idle upstream socket may be reused
only for a marked inference row, after the same caller,
scope, disable, pin and credential checks as on a fresh connection. The pool
adds the exact logical origin, gateway protocol version, custody slot, account
binding and credential generation to the transport's connection key. Inference
credentials remain per-request headers, not TLS client credentials or a
connection login. Built-in TLS does not resume across sockets; direct inference
keys additionally bind the authenticated route, account and credential
authority (chapter 01 §13.1). The gateway reserves its aggregate relay-buffer
budget before reading incoming relay bodies (chapter 02, credential gateway). The upstream peer may associate prior traffic with a live
connection, so a different authority or credential generation never uses
that socket. Only a fully sent request and cleanly drained response can return
a socket. On a protocol error before the reused socket's TLS stream accepts
any request plaintext, the gateway may replace the socket once within the
same exchange. A failed write may have emitted ciphertext, but the peer can
have received at most an incomplete request prefix. A failure after the TLS
stream accepts any request plaintext is not replaced (chapter 01 §13.1).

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

Generation lookups expose no bearer. Built-in bearer resolution requires
the integration's unforgeable concrete request and matching provider,
origin, reference, source authority and admitted generation. The
supported facade exposes no raw-text accessor or such constructor.
Copying identical key bytes between slots does not merge authority.

### 3.5 Credentials never reach a prompt or a hook

Do not expose credentials in prompt, metadata, hook, result, checkpoint
or observation. Hooks start cleared with only admitted nonsecret
environment and tree context. Evaluators start cleared with no tool,
store, provider or credential authority; only validated nested calls
return through the host. Exact reopen verifies canonical worker path
and bytes, not current override, and Custom cannot borrow native
enrollment by copying its strings. Snapshot secret exclusion is not a
promise against arbitrary data a shell writes.

### 3.6 Login surfaces

Login/logout/refresh/key edits are explicit operator actions, never
agent requests; MCP, named secrets, pairing and trust are CLI-only.
The host owns a cancellable opaque pending authority; only the initiating
connection gets the pinned challenge. Validate input without consuming
or exchanging it; check consent, deadline and CAS again at completion.
Classify failure at the real effect boundary, not by wording.

Native browser login uses revision-pinned PKCE S256, exact redirect
origin/authority/path/query and constant-time state. SSH refuses local
mode. Claude state is independent of verifier, which stays out of auth
URL. Pasted input is bounded/zeroized, echo disabled with cooked signals,
and terminal flags restored on every exit. Codex remote is pinned
device-code with server verifier checked against S256; secret codes/
verifiers are never logged/stored. Show one-time user code only to the
initiator; cancellation before approval writes no credential.

An MCP HTTP credential goes only to its configured endpoint URL; the client
runs no authorization discovery and follows no redirect.

MCP ignores unknown callback parameters but refuses duplicate recognized
ones, keeping redirect/state/issuer fences. Local uses the chosen
loopback redirect; remote uses supported device grant or bounded
paste-back (no listener; fallback only before displaying a device code).
Validate scope alphabet before rendering remedy text; never echo
arbitrary scopes or raw server text. Login-required/under-scoped calls
refuse and name operator login. Remote logout verifies before effects;
possible dispatched revocation failure quarantines, unsent restores.
Unavailable revocation, explicit local logout or changed binding may
retire locally without sending old secrets; say the grant may remain.
Imported direct API state keeps its exact credential binding; no silent
credential replacement or replay.

## 4. Effects and authority

### 4.1 One effect, one operation

Persist intent and one exact claimed operation before dispatch. Claims
are non-cloneable, internal, fence-bound; no public journal mutation.
Uncertainty requires reconciliation, not replay or invented outcome.
Approval is exact request/policy/environment/operation-bound. Tree seal
and adoption also require scoped evidence, not log-based inference.

### 4.2 Observations are not authority

One authoritative terminal result and immutable checkpoint under exact
lease/commit fences. SHM, logs, events, telemetry, display and provider
attribution are not semantic recovery or approval. Verify version,
line/head, content and exact binding on open; refusal writes nothing.
Product extensions, product read models and queue views grant no runtime
mutation. Restored queues pause; live dequeue is atomic/serial.
Imported conversation is new construction, not runtime recovery or
session/credential overwrite. Verify canonical bytes and exact supported
binding; carry clears obsolete execution grants. Unsupported runtime
schema does not authorize migration. Serialize record writers without
granting projections authority. Advisory provenance never restores
provider-native authority; only exact artifacts do.

SQLite SHM is temporary coordination, not persistent session authority. Ordinary
unsupported-runtime inspection preserves database and WAL bytes while allowing
temporary SHM updates during read-only database access. Another build's state
directory is never opened at all (chapter 02 section 2.5).
The same-key binding preflight uses those read-only snapshots, never runtime,
runner or credential authority. It reports release-owned executable compatibility
and inactive lineage separately; an MCP contract remains externally owned and
unaffected rather than being upgraded or guessed from its name. Differential
upgrade refusal is described in chapter 02 §4.5. Shell filesystem observations
are not persisted as machine-specific executor identity inputs (chapter 01 §5).
Within one runtime enrollment, each spawn revalidates the same canonical target,
device/inode, regular-file kind and executable mode. Replacement or alias
retarget refuses until a new runtime re-enrolls it. Existing exact route/auth
checks do not change.

Expose prior provider provenance only from durable evidence joined to
the exact retained assistant ID and matching dispatch plan, account,
configuration and credential authority. Stable descriptor semantics
are not fresh plan authority. Missing, ambiguous, imported or cross-
binding evidence is omitted; a generation change does not forge lineage.

### 4.3 Spend authority is separate and explicit

A key, env, plan or approval alone never dispatches paid platform work.
Ordinary open doesn't alter this authority. Export exact recovery token
before creating one fixed provider-wide authority; plan and confirm an
exact digest before publishing. Write request journal/token, witness
charge, then ledger reserve. Exact retry is idempotent; settlement or
abandonment does not refund lifetime envelope. A separate private XDG
witness detects restore; witness-ahead only recovers the exact journaled
pre-ledger window. Unjournaled snapshot, replacement descriptor or
reinitialization refuses before credentials or network. Coherent restore
and malicious same-user writer are outside the guarantee.

Hosted retrieval and image generation are template-granted side requests
on the exact session route/credential, bounded by the enrolled request
and retry budget. Codex/SuperGrok side calls spend inference permits.
OpenRouter search can bill even on a free model. Image generation is
single-dispatch after possible acceptance, never crash replay; no shipped
preset grants it. Hosted retrieval selection is owned by the preset TOML.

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
same rule; a skill's body is not frozen: the model reads it, and Claude's
`Skill` tool loads it, from disk when it is used, so its current bytes are what
the model sees. Nothing in `SKILL.md` grants a tool, an authority or a
permission: Claude Code front matter such as `allowed-tools` is ignored.

### 4.5 Installed-build inspection and private carry files

Product-owned read-only inspection proves no runtime admission. Carry
files are private, bounded portability input, never direct mutable state
or credential/dispatch authority.

### 4.6 Reload requests are a same-user local channel

Only the home switch enables same-user reload requests. Private
`run/reload-requests/` is outside state keys, with owner-only verified
no-follow regular files. Bind session, pid/start, state key and instance
nonce; refuse stale/wrong versions and mismatched expected binary.
Announce serviced sessions only; renew missing/replaced own announcements,
never remove another. Replacement of untaken request records superseded;
outcomes expire. Publish refusal/notice even unattached. Never restart,
handoff, redispatch or submit a continuation. Local stamped build probes
and reload intents/observations refuse on socket/web; client authentication
cannot mint that stamp. Actual host upgrade is an operator restart.

### 4.7 The host socket is a same-user local channel

Private `<home>/host/run/<state key>.sock` is 0600 beneath 0700 dirs.
Check socket path length, owner and kernel peer UID before reading;
unverifiable peers close silently. State-key lock owns bind/removal;
remove only own inode. Home-wide lock fences starts across all keys.
Check all kernel locks/sockets, no-follow owned private records and
non-writable-by-others dirs. Unsafe, unreadable, missing socket or stale
PID does not prove absence. Discovery never stops another host.

Same-user grants no more than a shell. Stdio can relay (also through an
authenticated SSH shell), verifies peer and dirs, consumes no separate
handshake and never retries ambiguous input. EOF detaches only. Bounded
discovery/welcome; failed checks refuse, not embed. Auto-start is explicit
local, only after proven absence, no installed unit or SSH marker. It
passes only the starter allowlist without credentials or overrides and
owns detached supervision/private bounded diagnostics.

Plan notices are advisory and same-user datagrams convey no authority;
upgrade remains stop/start under ordinary custody, not an RPC handoff.
Socket clients share home directory/session access, not trust or
local-only controls. Console consent, request validation, etags and
principal quotas still apply (§2.10). ChooseAccount binds an exact Ready
home reference only to the attachment; no credential/config write or
login; Continue submits through the ordinary ledger/queue.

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
again and clipped to 8 KiB per side. A request that names a child agent id
reads only that non-root node's own bound session, never a row of the attached
session; the tree root, an unknown node and a node without a bound session are
refused. A call id from any other session is refused rather than looked up
elsewhere. The canonical read redacts before it clips, over a window of the
256 KiB bound plus a 16 KiB margin: when the source runs past the window, the
last 16 KiB of the redacted text is held back as well, so a credential cut by
the window is never returned in part unless it is longer than the margin.
Result parts past the window are not concatenated.
An agent transcript (spec 03 §16) shows only a non-root node of the attached
session's tree, read from that node's own bound session; its tool rows carry the
already-redacted observations of committed calls, and their subject and detail
pass the same redaction and bounds as live rows. A history read never redacts
more than a 20 KiB window of any one argument or result string; past 64 KiB it
holds back the last 16 KiB of the redacted window, as the call-detail read does,
so a credential cut by the window is not shown in part. A JSON result past 64 KiB
is parsed with each string leaf and key cut to that window as it is read, so the
JSON key rule still redacts every leaf under a credential-named key.

Use the ordered text redactor (including unterminated private keys,
credential headers/tokens, URLs and assignments); keep syntax/quotes
around the marker. JSON preserves layout and redacts every string/number
leaf under a credential-named original key, at any depth; booleans/null
remain. Redact other strings and keys as text; discard later key collisions.
Keep safe usage prose/fields. Redaction followed by bounding is a fixed
point: move any cut that would make a new match. Reapplying to imported/
stored rows is a no-op; no exhaustive/adversarial guarantee.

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
does not stop a started step before its deadline. Evaluators
have independent queue, heap, stack, frame and output bounds, not an OS
sandbox. Saturation is loss; cancellation and bounded kill/reap remain
available if the worker stalls. Validate exact worker identity pre-spawn.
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
to operator-configured MCP metadata URLs. Model results and tool output
can carry sensitive data beyond the redactor's known patterns.

### Lease-time trust boundary

Take the store's synchronous coherent, nonregressing lease time at
actual admission, after waits, under lease gate. Match fixed boot/scope;
deadline equality, changed domain or clock failure refuse. Do not move
open handles across clock namespaces, refresh a receipt's TTL or use
observation time. Boot change requires explicit open and never revives
old grants. Provider start consumption/first poll, tool executor entry
after permits and evaluator source start are separate fenced boundaries.
Already admitted work remains owned/joined after expiry; evidence grants
no fresh start. Same-owner revival needs exactly the active lease, same
last fence, same host claim/clock and no intervening acquire or reopen.
Power loss retires the grant on new boot.

Credential clocks use system time in supported builds, not review dates.
Test clock seams are absent from default, release and maintainer and
confer no embedder authority. No shipped client or terminal appearance
config; host authorization, jobs, reload and native secret-input
restoration remain server-owned.
