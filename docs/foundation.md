# Foundation

## Run

The events are kept in PostgreSQL. For development, start the one in
[compose.yaml](../compose.yaml) and point the server at it:

```sh
docker compose up -d --wait
SHUTTLEPUB_DATABASE_URL=postgres://shuttlepub:shuttlepub@127.0.0.1:5432/shuttlepub \
  cargo run -p shuttlepub-server
```

`docker compose down` stops PostgreSQL and keeps its data in the `postgres`
volume; `docker compose down -v` removes the data too.

A database that already holds events written before nitinol 0.11 cannot be
migrated, and one that holds Notes received before `received_at` was stored as
an RFC 3339 string cannot read them back (see Persistence). There is nothing in
either to keep, so recreate it:

```sh
docker compose down -v
docker compose up -d --wait
```

`SHUTTLEPUB_DATABASE_URL` is required: without it, or when the database cannot
be reached or migrated, the server stops with an error before it listens. The
connection is made without TLS (see Persistence). Defaults: `127.0.0.1:3000`,
actor `http://127.0.0.1:3000/actor`. Override `SHUTTLEPUB_BIND`,
`SHUTTLEPUB_ACTOR` and comma-separated `SHUTTLEPUB_REMOTE_ORIGINS` (empty means
deny all remote access; empty entries are skipped, each entry is reduced to its
origin, and an entry that is not a URL stops the server at startup). Use the
`/actor` path on the public origin. Only explicitly trusted origins may be
listed, because they can resolve to internal addresses. Redirects and ambient
HTTP proxies are disabled. HTTP origins are for local testing; use HTTPS for
remote peers. This is an unauthenticated development service, not
internet-ready.

The server answers `POST /inbox` and `GET /actor` (ActivityPub, below),
`GET /openapi.json` (the generated `/api/v1` contract) and the `/api/v1`
contract stubs. The signing key is generated in memory at every start and is
never written anywhere.

## Architecture

Five crates, depending only downwards:

| Crate | Holds | Workspace dependencies | nitinol features |
| --- | --- | --- | --- |
| `kernel` | The aggregates (`Producer`, `Note`), their commands and events, the JSON codec the events are stored with, the values they are made of, the ports that are not external services (the local actor, HTTP signature verification) and `KernelError` | none | `contract` |
| `port` | The ports whose implementations are external services: delivering to a remote inbox, fetching a remote actor | `kernel` | none |
| `application` | Services, the reaction that delivers Accepts, the settings port (`AppConfig`) and `ApplicationError` | `kernel`, `port` | `eventsource` |
| `driver` | Adapters implementing the ports (remote HTTP client, HTTP signatures, the in-memory signing key, the local actor), loading the settings, `DriverError` | `kernel`, `port` | none |
| `server` | The composition root (`Handler`, `AppModule`), axum routes and middleware, the HTTP status mapping, the PostgreSQL wiring, starting the reaction, the `/api/v1` contract and `main` | `application`, `driver`, `kernel`, `port` | `eventsource`, `postgres` |

`kernel` and `port` do not depend on tokio, `nitinol-runtime`, axum, reqwest
or sqlx; `application` does not depend on axum, reqwest or sqlx
(`scripts/ci/structural-checks.sh` checks these and the table above). Kernel
types are written as JSON only to be stored: the events derive serde, and
`ActorId` and `ActivityId` implement it by hand, as the string they were given,
checked again when read back. `server` and `driver` convert at their boundary
with their own serde types.

Time is jiff's: `kernel` depends on jiff (1.x, with its `serde` feature) and
re-exports it as `kernel::jiff`, which the other crates use rather than
depending on jiff themselves. A point in time is a `jiff::Timestamp` and a
length of time one of jiff's duration types; `std::time::Duration` is left
only where tokio, nitinol or reqwest ask for one.

### Modules

Inside each crate, modules follow the domain's groupings rather than kinds of
type. A grouping a crate has nothing for has no module there. Identifiers more
than one grouping uses are in `kernel::id`; settings, errors, the signing key
and what the HTTP client and the HTTP signatures share have modules of their
own.

| Grouping | Module | `kernel` | `port` | `application` | `driver` | `server` |
| --- | --- | --- | --- | --- | --- | --- |
| This service itself | `community` | `LocalActor`, `PublicKey`, `LocalActorProvider` | | `LocalActorService` | `LocalIdentity` | `GET /actor` |
| A service that asked to federate | `producer` | `Producer`, `IsAccepted`, `AcceptFederation`, `RecordAcceptDelivered`, `RecordAcceptFailed`, `ProducerEvent`, `Follow`, `Accept` | | `ProducerService` | | |
| Checking what arrives | `intake` | `RemoteActor`, `HttpSignatureVerifier` | `RemoteActorResolver` | `IntakeService`, `InboundFollow`, `IdentifiedFollow`, `InboundCreate`, `IdentifiedCreate` | `SignatureVerifier`, `RemoteClient` as `RemoteActorResolver` | `POST /inbox` |
| A Note that arrived | `note` | `Note`, `ReceiveNote`, `NoteEvent` | | `NoteService` | | |
| Delivering | `delivery` | | `ActivityDelivery` | `AcceptDelivery`, `OutcomeNotRecorded` | `RemoteClient` as `ActivityDelivery`, request signing | starting and stopping `AcceptDelivery` |
| (shared) | | `id` (`ActorId`, `ActivityId`), `codec` (`JsonCodec`), `error` | | `eventsource` (`DependOnEventSourceSystem`), `config`, `error` | `remote` (`RemoteClient`), `keys` (`DevelopmentKey`), `config`, `error` | `app`, `database`, `error`, `api_v1`, `openapi` |

### Dependency injection (cake pattern)

- Every port is a trait paired with a `DependOn*` trait that hands out an
  implementation through an accessor, e.g. `RemoteActorResolver` /
  `DependOnRemoteActorResolver::remote_actor_resolver()`. External services
  (`RemoteActorResolver`, `ActivityDelivery`) are in `port`; the local actor
  (`LocalActorProvider`) and HTTP signature verification
  (`HttpSignatureVerifier`) are in `kernel`.
- A service is a trait whose supertraits are the `DependOn*` traits it needs
  and whose behaviour is in default methods; a blanket
  `impl<T: ...> Service for T {}` gives it to every type that provides those
  dependencies, and a `DependOn*Service` trait exposes it. Services have no
  struct and no fields: `LocalActorService`, `IntakeService`,
  `ProducerService`, `NoteService`.
- The aggregates run on nitinol's `EventSourceSystem`, which is not wrapped:
  `server::app::Handler` holds an `EventSourceSystem<PostgresStore>` as a field
  and hands it out through `application::eventsource::DependOnEventSourceSystem`.
  `ProducerService` and `NoteService` send commands to an aggregate's
  `AggregateProxy` with `ask_with_retry` (nitinol's default `RetryPolicy`) and
  queries with `exec`. An aggregate stopped on its idle timeout (see
  Persistence) stays known to the system until a dispatch fails to reach it;
  `ask_with_retry` absorbs that failure, and `ProducerService::is_accepted`
  asks once more when its `exec` fails that way, which replays the aggregate.
  The store is fixed to `PostgresStore` in `server`: the
  `Handler`, the axum state, `server::router` and the route functions take no
  store type parameter, and no feature switches the store. `application` stays
  generic over the store (`DependOnEventSourceSystem::Store`), so its tests run
  it over `InMemoryStore`.
- The current time is not a dependency: there is no port for it. It is read
  with `Timestamp::now()` where it is used and passed down as an argument.
  `driver::intake::SignatureVerifier` reads it when it verifies a request and
  hands it to the check of the request's `Date`, which takes it as an
  argument; request signing reads it to date a delivery; `POST /inbox` reads
  it when a Create arrives and passes it to `IntakeService::accept_create`.
- `Handler` owns the driver adapters and the system and implements every
  `DependOn*` trait; for services it answers `type FooService = Self`. The axum
  state is `AppModule(Arc<Handler>)` (`Clone`, `Deref<Target = Handler>`), and
  handlers call services only through accessors, e.g.
  `app.intake_service().accept_follow(..)`.
- Async port methods are declared as
  `fn f(&self, ..) -> impl Future<Output = ..> + Send` and implemented with
  `async fn`; service default methods return `impl Future + Send` with one
  `async` block. `async_trait` is used only to implement the traits nitinol
  declares with it (`Projector` for `AcceptDelivery`, `TxProvider` for
  `server::database::PoolTransactions`).
- To test a service, implement the `DependOn*` traits on a test type with fake
  ports and an `EventSourceSystem` over `InMemoryStore`;
  `application/tests/federation.rs` does this without any HTTP server, database
  or network.

### Errors

Each layer has a `thiserror` enum carried in an `error_stack::Report`
(`KernelError`, `ApplicationError`, `DriverError`, `ServerError`). Adapters
report request-time failures through the ports as one of the `KernelError`
classes, so `application` never sees driver types; `ApplicationError` keeps
the class. Only `server/src/error.rs` maps classes to HTTP statuses: invalid
signature and untrusted identity 401, origin not allowed and producer not
accepted 403, malformed 400, remote failure 502, internal (including an event
that could not be recorded) 500; error bodies are `{"error": <reason>}`.

## Federation boundary

`POST /inbox` accepts a Follow of this service's actor and a Create of a Note.
The inbox middleware (`server/src/intake.rs`) checks, and the first failing
check decides the answer:

1. Body larger than 256 KiB: 413.
2. `Signature` header missing or malformed (duplicated item, unquoted value,
   non-Base64 signature, invalid header name) or not covering all of
   `(request-target) host date digest content-type`: 401.
3. Body neither a Follow nor a Create (invalid JSON, other `type`; a Follow
   with a missing or non-string `id`/`actor`/`object`; a Create with a missing
   or non-string `id`/`actor`, or whose `object` is not an embedded `Note` with
   string `id` and `attributedTo`): 400.
4. The activity and its sender. A Follow (`IntakeService::identify_follow`):
   `id` not a URL 400; `object` not exactly this actor's id 401. A Create
   (`IntakeService::identify_create`): `id`, `actor` or the Note's `id` not a
   URL 400. Then the sender, the same checks for both: `Host` not this actor's
   host and port 401; `actor` not a URL 400; then the actor is resolved (origin
   not allowed, non-http(s) scheme or credentials in the URL 403; fetch
   failure, error status or document over 256 KiB 502; invalid document 400;
   document `id` not the requested actor or key `owner` not the actor 401;
   inbox not a URL 400 or not allowed 403); `keyId` not the actor's key id 401.
5. Signature verification: algorithm not `rsa-sha256` 401; `Date` missing,
   not an HTTP date (an IMF-fixdate such as `Mon, 21 Sep 2026 15:06:41 GMT`,
   or the obsolete RFC 850 and asctime forms, which are read as well) or more
   than 300 seconds away from the time the request is verified 401; unreadable public key 502;
   SHA-256 digest mismatch 401; signature mismatch 401.

The middleware is attached to the `POST` handler only, so other methods on
`/inbox` answer `405` without reading the body or contacting a remote.

A Follow that passed every check is recorded as the federation of the
producer its actor belongs to (`ProducerEvent::FederationAccepted`), and is
answered `202` once that is recorded (500 if it cannot be). The answer does
not wait for the Accept. A Follow repeated after its Accept was delivered is
answered `202` and records nothing.

A Create that passed every check is then checked in this order (see
`IntakeService::accept_create`): the Note's `attributedTo` is not exactly the
Create's `actor`, or the Note's id is on another origin than the actor, 401;
the actor's service is not an accepted producer 403; the Create's `to` and `cc`
(a single IRI or a list) contain none of
`https://www.w3.org/ns/activitystreams#Public`, `as:Public`, `Public`: `202`
and nothing is recorded. Otherwise the Note is recorded
(`NoteEvent::Received`, with the activity's JSON as it arrived) and `202` is
answered; a Note that is already recorded, whichever activity carries it, is
answered `202` and records nothing. A rejected activity records nothing.

### Producers and Notes

A producer (`kernel::producer::Producer`) is one service that asked to
federate, identified by the authority (`host[:port]`) of its actors' URLs:
Notes are signed by their authors, so any actor of an accepted service may send
them. It is accepted from the moment its federation is recorded, whether or not
its Accept arrived. A Note (`kernel::note::Note`) is identified by its object
id. Their aggregate ids are prefixed (`producer:`, `note:`), and their events
are stored under the families `shuttlepub.producer.v1` and `shuttlepub.note.v1`
(as `shuttlepub.producer.v1.ProducerEvent` and `shuttlepub.note.v1.NoteEvent`)
in JSON whose shape is fixed by
`kernel/tests/producer.rs` and `kernel/tests/note.rs`.

### Accept delivery

The Accept is delivered by `application::delivery::AcceptDelivery`, a nitinol
`Projector` of `ProducerEvent` that follows the whole journal in order
(`catchup_from_global`). For each `FederationAccepted` it delivers the Accept
(`{actor}/accepts/{Follow id}`, the Follow as `object`), signed with
`rsa-sha256` over the same five components under keyId `{actor}#main-key` and
dated, as an IMF-fixdate, with the time it is signed, and
records `AcceptDelivered` or, for a delivery error or error status,
`AcceptFailed` with the reason. A failed delivery is not retried later; the
remote gets another Accept by sending its Follow again. Remote HTTP times out
after 10 s (3 s to connect), so an unresponsive inbox holds the events behind
it back for at most that long.

The reaction polls the journal (every 250 ms, nitinol's default), so the
Accept is delivered some time after the Follow was answered, not at once. It is
started by `server::delivery::spawn_accept_delivery`, the only way to start it,
which saves its position as nitinol's projection offset once the outcomes of
the events it covers are recorded (in PostgreSQL, through a transaction
`server::database::PoolTransactions` opens), so a restart resumes after the
last position saved instead of sending past Accepts again. An event may still
be taken twice, after a failure or a restart, and its Accept delivered twice.
Its projector stops on the idle timeout like the aggregates (see Persistence)
and is started again by the next `ProducerEvent` appended, catching up from
the saved position. `server::delivery::AcceptDeliveryHandle` tells whether it
is running (`is_active`) and stops it (`stop`), whether or not it is running at
the time; after `stop` nothing appended starts it again.

`GET /actor` serves the actor as `application/activity+json` (`Application`
with `id`, `inbox` and `publicKey`) without a signature.

Emumet is not called. Its future capability/signing and relay requirements are
in [emumet-contract.md](emumet-contract.md).

## Persistence

Events are kept with nitinol 0.11's PostgreSQL provider (`nitinol-sqlx` 0.8,
`PostgresStore`): the journal, the projection offsets and the snapshots in one
database. Each journal row carries, besides the event type and the payload,
the content type of the payload (`application/json`, the `Format` of
`kernel::codec::JsonCodec`, which both events are written with) and the revision of the event's shape (1 for
both events); nitinol writes them from the event's declaration and refuses to
decode a row whose content type or revision is not the declared one.
nitinol-sqlx's migration 5, which adds those columns, fails on a journal that
already holds rows. No migration of the rows written before it is provided,
as there are none to keep: recreate the development database instead (see
Run).

`NoteEvent::Received` stores `received_at` as the RFC 3339 string jiff's serde
writes for a `Timestamp`, such as `"received_at":"2026-09-21T15:06:41Z"`.
Rows written when it was an object of `secs_since_epoch` and
`nanos_since_epoch` do not read back: the event stayed at revision 1 and no
migration of those rows is provided, as there are none to keep. Recreate the
development database instead (see Run).

At startup the server, in this order, reads the settings, generates
the signing key, connects to `SHUTTLEPUB_DATABASE_URL`, applies nitinol-sqlx's
migrations with `PostgresEventStore::migrate` (recorded in
`nitinol_migrations`), builds the `EventSourceSystem`, starts the Accept
delivery and then listens. On Ctrl-C (`server::serve`) it stops listening,
answering the requests already in flight first; then stops the Accept
delivery; then shuts the `EventSourceSystem` down (nitinol's `Shutdown`),
which stops every aggregate and projector, and ends once they have all
stopped. The application has no migrations of its own yet; one that adds a
read model will run its own with `sqlx::migrate!()`.

The system's processes stop after 5 minutes without a message
(`server::database::IDLE_TIMEOUT`, the system-wide default of nitinol's
`ProcessSystem`, which `server::database::event_source_system` takes as an
argument; there is no setting for it). The aggregates and the Accept
delivery's projector use that default, none sets its own. A stopped aggregate
is replayed from its events by the next command or query sent to it. A stopped
projector is started again by nitinol's projection activator as soon as an
event it follows is appended through the system, and resumes from its saved
offset. nitinol's watcher for appends by other writers is left at its default:
this service is the only writer of its database.

nitinol currently runs on a single node, and so does this service: one process
per database, with no locking or leader election between processes. That is
the scope of this stage, not of the role ShuttlePub takes on (the parts that
gain the most from horizontal scaling); what running on one node teaches is
meant to feed nitinol's clustering. nitinol-sqlx enables none of sqlx's TLS
features, so the connection to PostgreSQL is not encrypted and a server that
requires TLS cannot be used.

### Schema lock (niti)

The stored shape of `ProducerEvent` and `NoteEvent` is locked in
`.nitinol/lock/` by [niti](https://github.com/HalsekiRaika/nitinol), nitinol's
schema lock tool: for each event its shape, its revision and its content type,
and the versions of the crates outside the workspace its shape uses.
The events derive serde, so their shape, serde attributes included, decides
their JSON. `kernel/niti.toml` has the bodies of what else decides the stored
bytes hashed into the lock: `JsonCodec`'s `encode` and `decode`, the
hand-written `Serialize` and `Deserialize` of `ActorId` and `ActivityId`, and
`ActorId::parse` and `ActivityId::parse`, which those `Deserialize`
implementations call (a hash covers the body of its function only). The
kernel tests that pin the stored JSON of every event catch a change of the
bytes too.

How `received_at` is written is decided by jiff, which the shape records only
by its type, standing in for the encoding with jiff's version. nitinol depends
on another major version of jiff, so niti cannot tell which one defines the
type, locks the version as `unknown`, and `scripts/ci/schema-lock-check.sh`
prints a warning that jiff's encoding has to be confirmed by hand; the warning
does not make the check fail.

niti and `cargo niti` are in the development shell of `flake.nix`; niti brings
the nightly toolchain it compiles the workspace with. `.nitinol/lock/` is
committed with the code:

```sh
niti lock update                  # write .nitinol/lock/
scripts/ci/schema-lock-check.sh   # niti lock check
```

`scripts/ci/schema-lock-check.sh` fails when niti is not on `PATH`. CI and
`scripts/ci/structural-checks.sh` do not run it, as CI has no niti.

To change an event's shape, or a locked function: make the change, and
`scripts/ci/schema-lock-check.sh` fails, printing the difference and "raise
REVISION or revert the change, then run niti lock update". If the stored bytes
change, decide whether the revision has to be raised
(`#[event(revision = N)]`; both events are at the default 1) and how rows of
the earlier revision are read. Then run `niti lock update` and commit the
change of `.nitinol/lock/` with the code.

## Provenance

The layering and the `DependOn*` dependency injection follow
HalsekiRaika/architectured. The inbox middleware, the async port style and the
error-stack reports follow HalsekiRaika/stargate, and the HTTP signature
handling is adapted from its `driver/src/hasher.rs`, `driver/src/client/http.rs`
and `driver/src/signature/{signer,verifier}.rs`: the same http-msgsign-draft and
RSA-SHA256 primitives and signed components, with typed errors, size limits,
allowlisted destinations and a strict `Signature` header check instead of
unchecked unwraps. Upstream stargate's LICENSE is MIT, copyright (c) 2025
RechellaTek; its manifest declares MIT OR Apache-2.0. The MIT notice is
preserved in [stargate-license.txt](stargate-license.txt).

## Verification

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --all-features --locked
cargo build --workspace --locked
git diff --check
scripts/ci/structural-checks.sh
scripts/ci/schema-lock-check.sh   # in the development shell, where niti is
```

CI (`.github/workflows/lint-and-test.yml`) runs these, except the schema lock
check, and the `openapi-schema` job on pushes and pull requests to `main` and
`dev`. Federation tests start
their remote peers on ephemeral loopback ports.

Each layer tests over its own store. `kernel` tests the aggregates as pure
functions in `kernel/tests`, with no store. `application` tests the services
and the Accept delivery in `application/tests` with fake ports and nitinol's
`InMemoryStore`, without PostgreSQL. `port` holds only abstractions and has no
tests. Every `server` test that assembles the application does so over
PostgreSQL, the way `main` does: the inbox in `server/tests/federation.rs`, the
contract tests (`server/tests/openapi.rs`, `server/tests/quick_reaction.rs`),
`server/tests/persistence.rs` and the tests of `server/tests/process.rs` that
start the binary. `InMemoryStore` appears nowhere in `server`.

Those tests use the database `SHUTTLEPUB_TEST_DATABASE_URL` names if it is
set. Otherwise they use the `postgres` database of one PostgreSQL container
named `shuttlepub-test-postgres`, through the `docker` CLI, shared by every
test process (`cargo nextest` runs each test in a process of its own): a
process uses the container if it runs the pinned image, and otherwise removes
it and starts it anew; when several start it at once, one does and the others
wait for it. The container is left running after the tests, for the next run
to use; remove it with `docker rm --force --volumes shuttlepub-test-postgres`.
Its health check runs every 250 ms while it starts and every 30 s after that.
Each test creates a schema of its own in that database
(`shuttlepub_test_<unix seconds>_<uuid>`) and hands the application a URL
whose `options` set the connection's `search_path` to it, so the application,
in-process or as the binary, works in that schema without knowing of it; no
test creates or drops a database. When it ends, it stops the application it
started (the Accept delivery, then the event-sourcing system, or the binary)
and then removes the schema with `TestDatabase::remove`, which closes the
test's connections before dropping it. A test that does not call it, or that
fails before it, has its schema removed when the `TestDatabase` is dropped,
which waits for the server for at most a second and otherwise leaves the
server to finish. The schemas an interrupted run left behind are removed by a
later run once they are more than an hour old. When neither the URL nor
Docker is available those tests fail rather than pass. The systems the
in-process tests build stop their processes after 500 ms
(`TEST_IDLE_TIMEOUT` in `server/tests/support/postgres.rs`) rather than
`main`'s 5 minutes.

No test's result depends on how long it takes to run. The bounds of the
300-second window are checked by the unit tests of
`driver/src/intake/verifier.rs`, which pass the check of a `Date` a fixed time
as the current one. The tests in `server/tests` read the system's time like
the application does, and date their requests with the time they are sent,
which is accepted, or an hour away from it, which is rejected. The tests of
`application/tests` give the time a Note is received as a fixed `Timestamp`,
and run on tokio's paused clock (`start_paused`): an idle timeout passes, and
a stopped projector is started again, as virtual time advances, without
waiting in real time. Virtual time moves tokio's timers, not
`Timestamp::now()`, so no test depends on both. The `server` tests do I/O with PostgreSQL and HTTP, during which a
paused clock would advance on its own and fire timeouts early, so they wait
in real time, for a state rather than for a fixed delay:
`server/tests/idle_timeout.rs` keeps only what needs PostgreSQL, that a
restart after the Accept delivery stopped on its idle timeout and was started
again sends no Accept twice, and waits the 500 ms for it to stop.

Test names say what they check. In `server/tests/federation.rs`, the tests
whose names start with `order_` check which answer wins when one request
fails several checks. `server/tests/shutdown.rs` covers the end on the
shutdown signal:
`serving_ends_on_the_signal_with_every_process_of_the_system_stopped` and
`a_request_in_flight_at_the_signal_is_answered_before_the_system_shuts_down`.

## OpenAPI contract (`/api/v1`)

The server layer defines the `/api/v1` routes and types only; handlers are
stubs that answer an explicit `501` with error code `not_implemented`
(`server/src/api_v1.rs`). The OpenAPI 3.1 document is generated with utoipa from
`server/src/openapi.rs` and checked in as `openapi/shuttlepub.json`. Output is
deterministic (object keys sorted, two-space indent, trailing newline).
`GET /openapi.json` serves exactly the same content. Only `/api/v1` routes are
in the schema; `/inbox`, `/actor` and `/openapi.json` are not.

Regenerate after changing any route or DTO, and commit the result:

```sh
cargo run --locked -p shuttlepub-server --bin openapi
```

`server/tests/openapi.rs` fails when the checked-in file differs from the
generated output, and the `openapi-schema` CI job regenerates the file and fails
on any `git diff`. Routes have a single registration point: write a
`#[utoipa::path]` handler in `api_v1` and add it to `api_v1::router()` with
`routes!(handler)`. The macro takes the method and path from the attribute and
feeds both the axum router and the OpenAPI paths, so a route cannot exist
without its schema entry (register it any other way, e.g. a plain `.route(`, and
`server/tests/openapi.rs` fails). Only new schema types that no operation
references need an extra entry in `ApiDoc` (`components(schemas(...))`). Then
regenerate and update the snapshot expectations in `server/tests/openapi.rs`.
Stub handlers take no extractors so they answer `501` for any request. Errors
reported by handlers use `ErrorBody` (`code`, `message`, optional `details`);
framework-level 404/405 responses do not.

## Quick reaction contract (`/api/v1`)

Contract for favourite emoji at the top of the reaction picker and one
reaction per Profile and Note. **Contract only: nothing is stored or
synchronised yet.** All routes below are explicit `501 not_implemented` stubs
(`server/src/api_v1/quick_reaction.rs`); the `200`/`4xx` answers documented in
the schema describe the behaviour a future implementation must follow. The
UI-facing source of truth is the generated schema only.

| Method | Path | operationId | Request / success body |
| --- | --- | --- | --- |
| GET | `/api/v1/profiles/{profile_nanoid}/quick-reaction-settings` | `getQuickReactionSettings` | - / `QuickReactionSettings` |
| PUT | `/api/v1/profiles/{profile_nanoid}/quick-reaction-settings` | `putQuickReactionSettings` | `UpdateQuickReactionSettings` / `QuickReactionSettings` |
| GET | `/api/v1/profiles/{profile_nanoid}/notes/{note_id}/reaction` | `getNoteReaction` | - / `ReactionState` |
| PUT | `/api/v1/profiles/{profile_nanoid}/notes/{note_id}/reaction` | `putNoteReaction` | `PutReaction` / `ReactionState` |
| DELETE | `/api/v1/profiles/{profile_nanoid}/notes/{note_id}/reaction` | `deleteNoteReaction` | - / `ReactionState` |

Identifiers: `profile_nanoid` is Emumet's public Profile identifier (its
`/api/v1/profiles/{profile_nanoid}` routes use the same value; default nanoid
alphabet `A-Za-z0-9_-`, 1..=64 characters). `note_id` is the ShuttlePub `NoteId`
UUID. Emoji are `EmojiRef`: `{"type":"unicode","value":"👍"}` or
`{"type":"custom","id":"<stable id>"}`; the server answers `EmojiView`
(identity + `availability` + optional `unavailable_reason`, `shortcode`,
`image_url`). All five operations use the `bearer_auth` HTTP bearer scheme.

Semantics (also in the `quick_reaction` module docs and the operation texts):

- Favourites are an ordered list of at most 5 pairwise distinct emoji, shared by
  all devices of the Profile. A Profile that never saved reads as revision `0`
  with no favourites (no server-managed defaults).
- Settings `PUT` replaces the whole list and carries `expected_revision`. If the
  list equals the stored one the stored settings are returned with `200` and
  the revision is not bumped (so a retry after a lost response succeeds with the
  same result); otherwise a stale revision is `409 revision_conflict` with
  `current_revision`. Six or more favourites, duplicates and malformed
  identifiers are `400 invalid_request` with JSON-pointer `details`.
- A favourite that became unavailable is kept and flagged (never deleted or
  substituted). `PUT` may keep it (reordering) but cannot newly add an
  unavailable emoji: `422 emoji_unavailable`.
- Reaction `PUT` is idempotent and replaces a different previous emoji (the
  picker UI deletes first, but replacement is part of the API); an unavailable
  emoji is `422 emoji_unavailable`, checked before the repeat no-op rule (repeating
  the already selected emoji after it became unavailable is also `422`). `DELETE` always answers `200` with
  `emoji: null`, also when nothing was selected and **also when the selected
  emoji is unavailable**. Reaction requests carry no revision (last write wins).
- Other errors: `401 unauthorized`, `403 forbidden` (caller may not act as the
  Profile), `404 not_found` (unknown Profile or Note), always the common
  `ErrorBody`. `ErrorCode` gained `revision_conflict` (409) and
  `emoji_unavailable` (422) for this contract.

Tests: `server/tests/quick_reaction.rs` covers type serialization/validation,
schema constraints (`maxItems: 5`, `uniqueItems`), fixtures and the explicit
`501` for every route. `tests/fixtures/quick_reaction/schema_cases.json` holds
schema valid/invalid payloads (0/5/6 favourites, duplicates, unavailable,
conflict, errors) and `scenarios/*.json` hold ordered request/response
sequences (retry, conflict, unavailable favourite, deleting an unavailable
reaction). Every payload is validated against the generated schema, and the
scenarios are replayed against a small reference model of the semantics above
that lives in the test only.

### External custom emoji (`remote-emoji-reuse-api-contract`)

Extends the contract above for reactions made with a custom emoji of another
server. Still contract only (`501` stubs): nothing is fetched, cached or
federated. `EmojiRef` is unchanged; the extra facts are optional `EmojiView`
fields and an optional `view` on the `EmojiReactionCount` chip of the personal
domain content contract (`personal_domain.rs`,
[personal-domain-content-contract.md](../server/docs/personal-domain-content-contract.md)):

- `origin` (same canonical host form as the `ControlDomain` of the domain
  controls that contract projects): present
  exactly for external emoji. Because the server always sends `view` for custom
  emoji chips, the UI decides the globe mark per chip from `view.origin`;
  same-named emoji of different servers are different chips (different `emoji`
  id and `origin`).
- `image_state` (`present` | `missing`), independent of `availability`: a
  missing image is shown as `:shortcode:` and an `available` emoji can still be
  selected; after the origin deleted it and the local copy expired (the
  period is not part of the contract) it is `unavailable` + `missing`.
- `usage` (`existing_reaction_only` | `anywhere`): an external emoji is
  `existing_reaction_only`: never in the picker, recents or
  favourites. Settings `PUT` with one is `422 emoji_usage_not_allowed` at
  `/favorites/{index}` and no settings answer lists one.
- Reaction `PUT` check order, first match answers: availability (`422
  emoji_unavailable`) → same as the current selection (`200` no-op) → external
  emoji without a chip of it on the Note (`422 emoji_usage_not_allowed`) →
  external emoji while the Profile reacted with another emoji (`409 conflict`,
  no direct replacement, current reaction stays) → select (`200`). The chip and
  conflict rules only apply to `existing_reaction_only` emoji; Unicode and
  same-server custom emoji keep the replacement behaviour. `DELETE` is
  unchanged. Delaying the call that removes a reaction and suppressing
  repeated notifications add nothing to any response, so no field exists for
  them.
- `ErrorCode` gained `emoji_usage_not_allowed` (422); `putNoteReaction` now
  documents a `409` (`ErrorBody`).

Tests: scenarios `remote_*.json` (piggy-back lifecycle, missing chip, 409,
local replacement, availability first, missing image, never a favourite) are
replayed by the same reference model; `schema_cases.json` gained the
response cases of external custom emoji; `tests/fixtures/personal_domain/remote_emoji_chips.json` checks the
per-chip origin guarantee (`EmojiReactionCount::check_consistency`).
