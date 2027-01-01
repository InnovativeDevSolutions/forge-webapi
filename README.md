# forge-webapi

Standalone Web API for [Forge](https://github.com/InnovativeDevSolutions/forge), the Arma 3 persistent-server framework.

Forge's game-server persistence used to live in a Rust extension (`arma-rs`) that only runs while the Arma server is running — if the server crashed, unsaved session data could be lost. `forge-webapi` moves persistence out of the game process: a Rust HTTP API backed by SurrealDB, serving one or more Forge servers, so data survives a server crash and can be shared across servers.

## Architecture

One `docker compose` file per community:

```
Arma 3 server(s) ──webRequest──▶ forge-api (Rust, axum) ──▶ SurrealDB
                                    ▲ 8080 (public)
                                    │
                              SurrealDB 8000 (internal network only)
```

- **forge-api** — Rust API (`crates/forge-api`). Stateless; all durable state lives in SurrealDB.
- **SurrealDB** — the persistence store (namespace `forge`, database `main` by default). It is not exposed to the network — its port is bound to localhost only, for local debugging. On startup the API defines its tables (`DEFINE TABLE IF NOT EXISTS ... SCHEMALESS`, see `crates/forge-api/src/db.rs`), so a fresh database works on first boot with no manual migration step; the step is idempotent and leaves existing data alone.

Each community runs its own stack — there is no shared hosted API.

## Quickstart

```sh
cp .env.example .env   # set a real SURREAL_PASSWORD
docker compose up --build
curl http://localhost:8080/health
# {"status":"ok","database":"connected"}
```

Or run the API directly (needs a SurrealDB on `SURREAL_ENDPOINT`):

```sh
export SURREAL_PASSWORD=...   # required, no default
cargo run -p forge-api
```

[Forge Host](https://github.com/InnovativeDevSolutions/forge) can also run the API without Docker: it includes this crate as a library (`forge_api::Server`) and runs it inside its own process.

## Upgrading from SurrealDB 3

The stack uses SurrealDB 4.1.5. Data stored with SurrealDB 3 (Forge v2.0.0 and earlier) has to be converted once. SurrealDB calls this conversion experimental, and SurrealDB 3 can't open the data afterwards, so make a backup first. Until the data is converted, SurrealDB 4 refuses to open it and leaves it unchanged.

1. Stop the Arma server, then stop the stack and copy its data out, before updating anything else:

   ```sh
   docker compose stop
   docker compose cp surrealdb:/data ../forge-db-backup
   ```

2. Check that `../forge-db-backup/forge.db` has files in it. It holds all player data, so keep it private.
3. Update this folder (`git pull`), then start once with the conversion turned on.

   PowerShell:

   ```powershell
   $env:SURREAL_EXPERIMENTAL_UPGRADE_FROM_3X = "true"
   docker compose up -d --build
   Remove-Item Env:SURREAL_EXPERIMENTAL_UPGRADE_FROM_3X
   ```

   Linux or macOS:

   ```sh
   SURREAL_EXPERIMENTAL_UPGRADE_FROM_3X=true docker compose up -d --build
   ```

4. Check that `http://localhost:8080/health` says `"database":"connected"`. From now on, start the stack as usual.

If SurrealDB keeps restarting, `docker compose logs surrealdb` shows why.

To go back, return this folder to the version you had. `down -v` deletes the converted data, so only run it once you have checked the backup:

```sh
docker compose down -v
docker compose create surrealdb
docker compose cp ../forge-db-backup/. surrealdb:/data
docker compose up -d --build
```

## Configuration

| Variable | Default | Description |
|---|---|---|
| `FORGE_API_BIND` | `0.0.0.0:8080` | Address the API listens on |
| `SURREAL_ENDPOINT` | `127.0.0.1:8000` | SurrealDB endpoint, `host:port` — no scheme (the HTTP engine adds it) |
| `SURREAL_NAMESPACE` | `forge` | SurrealDB namespace |
| `SURREAL_DATABASE` | `main` | SurrealDB database |
| `SURREAL_USER` | `root` | SurrealDB username |
| `SURREAL_PASSWORD` | *(required)* | SurrealDB password — no default |

**Security note:** the original Forge extension shipped `root`/`root` as SurrealDB defaults. This API deliberately has no password default — it refuses to start without `SURREAL_PASSWORD`. Set a long random password in `.env` (`.env` is gitignored; never commit it).

### Database connection and timeouts

- **Startup:** the API tries SurrealDB 5 times (each attempt capped at 10 s). If none succeeds it still starts listening, `/health` reports `"database":"unavailable"`, persistence routes answer `503`, and it keeps reconnecting every 5 s in the background. No restart is needed once SurrealDB is up.
- **While running:** the connection is checked every 30 s and replaced on failure, and refreshed every 30 min before the root token expires.
- **`/health`:** always answers `200` while the API process is up. Its `database` field comes from a real `RETURN 1` query capped at 2 s: `connected`, or `unavailable` with an `error` explaining why.
- **Docker:** both services have healthchecks and `restart: unless-stopped`, and the API waits for SurrealDB to report healthy before it starts. The API's healthcheck is liveness only, so it stays healthy while SurrealDB is down.
- **Requests:** a request that takes longer than 8 s in total (all of its SurrealDB queries included) answers `504`. This stays under the Arma extension's 10 s HTTP timeout (`[api] timeout_ms`), so the game server sees a clear error instead of its own timeout.

## Arma 3 / CORS

Arma 3's `webRequest` forces the `Origin` header to start with `arma://` (the `"origin"` key in the SQF request hashmap, e.g. `"forge"` → `Origin: arma://forge`) and sends a CORS preflight (`OPTIONS`) before every request. A wildcard `Access-Control-Allow-Origin: *` does not satisfy that, so the API echoes back the exact `arma://*` Origin it receives and answers preflights for `GET`/`POST`/`PUT`/`DELETE`/`OPTIONS`. See `crates/forge-api/src/cors.rs` and the example in `examples/sqf/webrequest_health.sqf`.

## Player data: bank, garages, lockers, phones, orgs

The persistent player state the original extension held in memory:
bank accounts, garages (stored vehicles + the virtual garage of
unlocked vehicle classnames), lockers (stored items + the virtual
locker of unlocked equipment classnames), phones (contacts, messages,
emails) and organizations. The API only loads and saves these records:
the rules for changing them (transfers, PINs, invites, credit, store
checkouts, contracts) run on the game server. Grounded in
`lib/services/src/bank.rs`, `garage.rs`, `locker.rs`, `phone.rs`,
`org.rs`, `v_garage.rs`, `v_locker.rs` and the matching models in
`lib/models/src/`.

**Auth: these endpoints are unauthenticated for now.** Auth (player
login screen in-game, the API issuing a token, player endpoints only
answering with a valid token) was parked by Jacob as a to-do for later — do not mistake the
absence of auth here for a decision that it is unnecessary: any caller
can currently read and mutate any player's bank, garage, locker,
phone and org data.

- **Bank** (`player_bank`: `uid`, `name`, `bank`, `cash`, `earnings`,
  `pin`, `transactions`). Money is `f64`, as the original stores it;
  the PIN is a four-digit number (1000–9999). `PUT /players/{uid}/bank`
  replaces the whole account (the hot-state save); `DELETE` removes it.
- **Garage** (`player_garage`: `uid`, `vehicles` keyed by plate).
  At most **5 vehicles**; a stored vehicle's plate is a server-side
  UUID v4, as the original generates it. `fuel`/`damage` are 0.0–1.0
  and hit-point arrays (`names`, `selections`, `values`) must match
  in length with values 0.0–1.0. **Virtual garage**
  (`player_vgarage`: `uid`, `cars`, `armor`, `helis`, `planes`,
  `naval`, `other`) holds the unlocked vehicle classnames; adding one
  that is already unlocked is a no-op.
- **Locker** (`player_locker`: `uid`, `items` keyed by classname).
  At most **25 unique items**; storing a classname that is already
  there overwrites it. Items are `{category, classname, amount}` with
  `amount >= 1`. **Virtual locker** (`player_vlocker`: `uid`,
  `items`, `weapons`, `magazines`, `backpacks`) holds the unlocked
  equipment classnames.
- **Phone** (`player_phone`: `uid`, `contacts`, `messages`, `emails`).
  Init seeds contacts with the player themself and the Field
  Commander (`field_commander`). Messages and emails are indexed on
  both sides (once for a self-message/email); the Field Commander
  cannot *receive* player messages or emails but can send them.
  Message ids are `phone-message:{from}:{to}:{sequence}`, email ids
  `phone-email:{from}:{to}:{sequence}`; an empty email subject
  becomes `"No subject"`. Deleting removes only the requesting
  player's copy. Sends accept a client-supplied `id` (the extension
  pre-assigns ids) and are idempotent per phone — sending the same id
  twice does not duplicate it. `DELETE /players/{uid}/phone` removes the
  whole phone.
- **Actor** (`player_actor`: `uid`, `name`, `loadout`, `position`,
  `direction`, `stance`, `email`, `phoneNumber`, `state`, `holster`,
  `rank`, `organization`). UIDs are numeric, 12–17 digits (the relaxed
  single-player rule).
- **Orgs** (`org`: `orgId`, `owner`, `name`, `funds`, `reputation`,
  `creditLines`, `assets`, `fleet`, `members`, `pendingInvites`).
  The owner is not in `members`. Every player starts in the
  **`default`** org (auto-created on first use, owner `"server"`);
  registering moves the requester out of it. Org ids are alphanumeric
  plus underscores. Credit line amounts are rounded to cents, with a 10%
  default interest rate.

| Method | Path | Purpose |
|---|---|---|
| `POST` | `/players/{uid}/bank` | Create a bank account (`name`, `pin`; 409 if it exists) |
| `GET` | `/players/{uid}/bank` | One account |
| `PUT` | `/players/{uid}/bank` | Replace the whole account (hot-state save; creates if missing) |
| `DELETE` | `/players/{uid}/bank` | Remove an account |
| `POST` | `/players/{uid}/garage` | Create an empty garage (409 if it exists) |
| `GET` | `/players/{uid}/garage` | One player's garage |
| `PUT` | `/players/{uid}/garage` | Replace the whole garage (bulk sync, max 5 vehicles) |
| `DELETE` | `/players/{uid}/garage` | Remove a whole garage |
| `POST` | `/players/{uid}/vgarage` | Create an empty virtual garage |
| `GET` | `/players/{uid}/vgarage` | Unlocked vehicle classnames |
| `DELETE` | `/players/{uid}/vgarage` | Remove a whole virtual garage |
| `GET` | `/players/{uid}/vgarage/{category}` | Unlocked classnames of one category |
| `POST` | `/players/{uid}/vgarage/{category}` | Unlock classnames |
| `DELETE` | `/players/{uid}/vgarage/{category}/{classname}` | Remove one unlocked classname |
| `POST` | `/players/{uid}/locker` | Create an empty locker (409 if it exists) |
| `GET` | `/players/{uid}/locker` | One player's locker |
| `PUT` | `/players/{uid}/locker` | Replace the whole locker (bulk sync, max 25 items) |
| `DELETE` | `/players/{uid}/locker` | Remove a whole locker |
| `POST` | `/players/{uid}/vlocker` | Create an empty virtual locker |
| `GET` | `/players/{uid}/vlocker` | Unlocked equipment classnames |
| `DELETE` | `/players/{uid}/vlocker` | Remove a whole virtual locker |
| `GET` | `/players/{uid}/vlocker/{category}` | Unlocked classnames of one category |
| `POST` | `/players/{uid}/vlocker/{category}` | Unlock classnames |
| `DELETE` | `/players/{uid}/vlocker/{category}/{classname}` | Remove one unlocked classname |
| `POST` | `/players/{uid}/phone` | Initialize a phone (201 new, 200 existing) |
| `GET` | `/players/{uid}/phone` | Whole phone payload (contacts, messages, emails) |
| `DELETE` | `/players/{uid}/phone` | Remove a whole phone |
| `POST` | `/players/{uid}/phone/contacts` | Add a contact |
| `DELETE` | `/players/{uid}/phone/contacts/{contactUid}` | Remove a contact |
| `GET` | `/players/{uid}/phone/messages` | List messages |
| `POST` | `/players/{uid}/phone/messages` | Send a message (optional client-supplied `id`; idempotent per phone) |
| `POST` | `/players/{uid}/phone/messages/{messageId}/read` | Mark a message read |
| `DELETE` | `/players/{uid}/phone/messages/{messageId}` | Delete a message (own copy only) |
| `GET` | `/players/{uid}/phone/emails` | List emails |
| `POST` | `/players/{uid}/phone/emails` | Send an email (optional client-supplied `id`; idempotent per phone) |
| `POST` | `/players/{uid}/phone/emails/{emailId}/read` | Mark an email read |
| `DELETE` | `/players/{uid}/phone/emails/{emailId}` | Delete an email (own copy only) |
| `POST` | `/players/{uid}/actor` | Create an actor (409 if it exists) |
| `GET` | `/players/{uid}/actor` | One player's actor |
| `PUT` | `/players/{uid}/actor` | Replace the whole actor (hot-state save; creates if missing) |
| `DELETE` | `/players/{uid}/actor` | Remove an actor |
| `POST` | `/orgs` | Register an org (201; 409 if the id exists) |
| `GET` | `/orgs/{id}` | One org |
| `PUT` | `/orgs/{id}` | Replace the whole org record (hot-state save; creates if missing) |
| `DELETE` | `/orgs/{id}` | Remove an org record (the game server moves its members first) |
| `GET` | `/orgs/{id}/members` | Member roster |
| `POST` | `/orgs/{id}/members` | Ensure a player is on the roster |
| `DELETE` | `/orgs/{id}/members/{uid}` | Remove a member |
| `GET` | `/orgs/{id}/assets` | Org assets |
| `GET` | `/orgs/{id}/fleet` | Org fleet |
| `GET` | `/headquarters` | Every office in use: org, location and floor |

## Task completion log

Each time a task ends on a game server (succeeded, failed or aborted), the
server posts one record to `POST /tasks/completions`. Live task state stays
on the game server; this is the history. Records are append-only and the API
sets `completionId` and `completedAt` (unix seconds).

| Field | Notes |
| --- | --- |
| `taskId`, `taskType`, `title` | `taskId` is required |
| `outcome` | `succeeded`, `failed` or `aborted` |
| `reason` | Why it failed or was aborted |
| `orgId`, `requesterUid` | Org that took the contract and who requested it |
| `participants` | `[{ uid, name }]` |
| `payout` | `{ funds, reputation, equipment, supplies, weapons, vehicles, special }`; funds and items only on success, reputation is the success or failure rating |
| `rewardApplied`, `rewardFailures` | Whether the org rewards applied cleanly (success only) |
| `durationSeconds` | Task start to end |
| `serverId`, `missionName`, `worldName` | Where it ran (`serverId` is the server name) |

| Method | Path | Description |
| --- | --- | --- |
| `POST` | `/tasks/completions` | Record a completion (201) |
| `GET` | `/tasks/completions` | Newest first; `?orgId=`, `?taskId=`, `?outcome=`, `?limit=` (default 50, max 500) |
| `GET` | `/tasks/completions/{id}` | One record by `completionId` |

Without a database connection the player-data routes answer `503
database unavailable` (SurrealDB errors answer `502`); `/health` is
unaffected. Changes are sent by the game server as JSON —
Arma's `webRequest` documents no request-body key, so there is no SQF
example for them.

## Roadmap

- [x] Skeleton: health endpoint, SurrealDB connection, `arma://` CORS, Docker
- [x] Player data: bank, garages, lockers, phones, orgs
- [x] Thin the Arma extension down to a bridge: player data (actor, bank,
      garages, lockers, phones, orgs) persists only through the API
- [ ] Auth for game servers and web UI clients
- [x] Contract completion log (task/CAD state itself stays per-mission in the
      extension)
- [x] Remove the extension's legacy SurrealDB migration path

## License

TBD — expected to match the Forge project license; to be confirmed.
