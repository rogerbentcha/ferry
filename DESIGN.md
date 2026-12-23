# Ferry — design & implementation contract

Ferry is a **self-hosted, single-node alternative to Render**, written in Rust.
You point it at a git repo (or a local directory, or a Docker image) and it
builds, deploys, routes, scales and heals your apps — web services, private
services, background workers, cron jobs and static sites — plus managed
Postgres/Redis, env groups, custom domains with automatic HTTPS, deploy
webhooks and `render.yaml`-compatible blueprints. Docker is the only runtime
dependency.

This document is the **contract** between crates. Public signatures in
`crates/*/src/lib.rs` are fixed; if you believe one must change, say so in
your report instead of changing it (except inside your own crate's private
code).

---

## 1. Render parity

| Render feature | Ferry |
|---|---|
| Web services, private services, background workers, cron jobs, static sites | ✅ `ServiceType` |
| Deploy from Git (auto-deploy on push) | ✅ a connected GitHub account deploys on push with nothing to set up on a repository: its GitHub App delivers the pushes to `/hooks/github` (§18); a webhook added to a repository by hand works too; any git URL incl. local paths |
| Connect GitHub / GitLab, pick a repository and a branch, deploy private repositories | ✅ git connections: the account authorizes the server on the provider's own pages — a GitHub App, a GitLab OAuth application — or with an access token (§18) |
| Deploy prebuilt Docker image | ✅ `image` / runtime `image` |
| Native runtimes (Node, Python, Go, Rust, Ruby, static) + Dockerfile | ✅ builder detection + generated Dockerfiles |
| Zero-downtime deploys + health checks | ✅ blue/green per deploy, `health_check_path` |
| Rollbacks, deploy history, build logs | ✅ |
| Manual deploy, deploy hooks (secret URL) | ✅ `/hooks/deploy/{id}?key=` |
| Env vars, secret files → env vars, environment groups | ✅ env vars + env groups (no secret files) |
| Private network (`service-name:port`) | ✅ user-defined Docker bridge + DNS aliases, one per environment |
| Environments (staging next to production) | ✅ environments (§23): a private network each, the same service and datastore names in each, `<service>.<env>.<domain>`; no projects above them |
| Managed Postgres, Key Value (Redis) | ✅ containers + volumes, internal & external URLs |
| Persistent disks | ✅ named volume, recreate deploys, 1 instance |
| Custom domains + free TLS | ✅ ACME HTTP-01 (Let's Encrypt) |
| A subdomain per service (`<name>.onrender.com`) | ✅ `<service>.<domain>` under the server's domains: the one it is started with, and domains connected while it runs and verified through their DNS (§21) |
| Manual scaling (instances) | ✅ round-robin in the proxy |
| Instance types (`plan`) | ✅ memory/CPU limits per service and datastore (server defaults 512 MiB / 1 CPU); blueprint `plan` → limits (§14) |
| Suspend / resume, restart | ✅ |
| One-off jobs | ✅ `ferry run` |
| Blueprints (`render.yaml`) | ✅ `ferry blueprint apply` (same schema, subset) |
| Logs (build + runtime, live tail), basic metrics | ✅ SSE streams, CPU/mem in status, live host and container metrics, the requests and latency of each service, and their last 24 hours, the server's own log in the dashboard (§22) |
| Dashboard, CLI, REST API | ✅ |
| `ferry up` (deploy a local directory without git) | ➕ Ferry extra |

Out of scope for v1: multi-node, autoscaling, PR previews, private registries
auth, secret files, IP allow lists, teams/RBAC.

## 2. Architecture

```
                 ┌──────────────────────────── ferryd (one process) ─────────────────────────────┐
  browser /      │                                                                                 │
  curl     ────► │  ferry-proxy  :8080/:443 ── Host header ──► RouteTable ──► 127.0.0.1:<hostport> ─┼──► app containers
                 │      ▲   (ACME http-01, TLS SNI via ferry-tls)      ▲                             │     (ferry network)
                 │      │                                               │ swap after health check    │
  ferry CLI ───► │  ferry-api  :7878  (REST, SSE logs, webhooks, dashboard)                           │
  dashboard      │      │ Store (CRUD)          │ Arc<dyn Engine>                                     │
                 │      ▼                        ▼                                                     │
                 │  ferry-core::Store ◄──── ferry-engine ──► ferry-build (git + docker build)        │
                 │   (SQLite ferry.db)          │  deploy workers, reconciler, cron, datastores       │
                 │                              └──► ferry-docker (bollard) ──► Docker daemon          │
                 └─────────────────────────────────────────────────────────────────────────────────┘
```

### Crates (one owner each)

| crate | kind | depends on | responsibility |
|---|---|---|---|
| `ferry-core` | lib | — | models, DTOs, config, `Store` (SQLite), env resolution, naming, `Engine` trait, `TlsHooks` trait, validation, resource limits (`resources`: ranges, size / CPU parsing and formatting), cron schedules, git URL helpers, git connections (§18), the server's domains (§21), the server's own log kept in memory (`server_logs`, §22), environments (§23). **Frozen.** |
| `ferry-docker` | lib | core | typed Docker wrapper (containers, images, volumes, networks — made and removed —, logs, stats, exec) |
| `ferry-build` | lib | core | git fetch / archive extract, the branches of a remote (`git ls-remote`), runtime detection, Dockerfile generation, `docker build` |
| `ferry-scm` | lib | core | git providers (§18): GitHub / GitLab REST clients, authorizing an account in the browser (GitHub App manifest + installation, GitLab OAuth), the tokens of a connection (minted or renewed on demand), which connection reads a repository |
| `ferry-proxy` | lib | core | `RouteTable`, HTTP/HTTPS reverse proxy, websockets, error pages, request counts (`RequestStats`, §22) |
| `ferry-tls` | lib | core | ACME certificates, SNI resolver, `TlsHooks` impl, the state of each certificate (`Certificates`) |
| `ferry-engine` | lib | core, docker, build, proxy, scm | `FerryEngine: Engine` — deploys, reconciler, cron, jobs, datastores, logs, verifying domains (§21), server metrics, the proxy's requests and their 24-hour history, what `/metrics` publishes (§22) |
| `ferry-api` | lib | core, build, scm | axum router: REST, SSE (logs, the server's own log + `/api/v1/events`), webhooks, blueprints, OpenAPI + Swagger UI, git connections (§18; `build` only for the branches of a remote), the Prometheus text format of `/metrics` (§22), serves the embedded web client (`web/dist`) |
| `ferry-cli` | bin `ferry` | core | CLI client |
| `ferryd` | bin | all | wiring (already written) |

Leaf crates must not depend on each other beyond this table.

## 3. Networking model (important on macOS)

* One user-defined bridge network per **environment** (§23):
  `Naming::environment_network(env)` — `Naming::network()` (= `name_prefix`,
  default `ferry`) for `production`, the network every workload joined
  before environments existed, and `{prefix}-env-{name}` for the others.
* Every service container joins the network of its service's environment
  with DNS alias **`<service-name>`**; every datastore its own environment's
  with alias **`<datastore-name>`**; job runs their service's, without an
  alias. Services talk to each other at `http://<name>:<port>` and to
  datastores via `internal_url()` — inside their environment only: a
  container shares no network with another environment's, so its names don't
  resolve there and its addresses are not routed (but see §15 for the
  ports Ferry publishes).
* Containers that listen (web, private, static) publish their port on
  **`127.0.0.1:<ephemeral>`** (`PortPublish { host_ip: "127.0.0.1", host_port: None }`).
  The proxy and health checks connect to `127.0.0.1:<host_port>`. **Never use
  container IPs** — they are unreachable from the host on Docker Desktop.
  Ephemeral host ports can change when Docker restarts a container, so the
  engine refreshes routes from `inspect`/`list` data in every reconcile pass.
* Datastores publish on `config.datastore_bind_ip:<fixed host_port>` (allocated
  once with `ferry_docker::free_host_port()` and stored).
* Public hostnames: `<name>.<domain>` under every served domain of the
  server (§21) — the base domain (default `localhost`: browsers resolve
  `*.localhost` to 127.0.0.1) and the domains connected to it — plus custom
  domains. Outside `production`: `<name>.<environment>.<domain>`
  (`Service::host_label`). Dashboard: `ferry.<base_domain>` routed to the API address
  (service id `__dashboard`). A `*.localhost` dashboard host is routed for
  clients on the machine only (`RouteTable::set_local_service_routes`: a
  loopback peer, an SSH tunnel's end): browsers send such a name to their
  own machine, so from anywhere else it is a forged `Host`, answered 404.

## 4. Docker resource naming & labels

Always use `ferry_core::Naming` (from `config.naming()`). A service or
datastore is named by its **qualified name** `{q}`
(`Service::qualified_name`, `Datastore::qualified_name`): its name in
`production`, `<name>.<environment>` elsewhere — the same form as its
hostnames (§23). Names are unique in their environment only (§23), so the
same `api` in two environments needs two of everything:

| Resource | Name | `api` / `db` of `production` | of `staging` |
|---|---|---|---|
| image | `{prefix}/{q}:{deploy_id}` | `ferry/api:dep-…` | `ferry/api.staging:dep-…` |
| service container | `{prefix}-{q}-{deploy_short}-{rand6}` | `ferry-api-1a2b3c4d-9f8e7d` | `ferry-api.staging-1a2b3c4d-9f8e7d` |
| job container | `{prefix}-job-{q}-{job_short}` | `ferry-job-api-5e6f7a8b` | `ferry-job-api.staging-5e6f7a8b` |
| datastore container | `{prefix}-ds-{q}` | `ferry-ds-db` | `ferry-ds-db.staging` |
| datastore volume | `{prefix}-ds-{q}-data` | `ferry-ds-db-data` | `ferry-ds-db.staging-data` |
| service disk | `{prefix}-svc-{service_id}-disk` | by id | by id |
| network | `{prefix}` (`production`), `{prefix}-env-{environment}` | `ferry` | `ferry-env-staging` |

* `production` keeps the names of a server set up before environments: an
  upgrade renames nothing and restarts nothing.
* The environment is joined with a `.`, which names never hold: a `-` join
  would mix up `db` of `qa-1` and `1-db` of `qa` (`ferry-ds-qa-1-db`), or
  `db` of `staging` and `staging-db` of production. Docker accepts the `.`
  in container, volume and image names
  (`naming::tests::names_never_clash_across_environments`).
* The private hostname (network alias) stays the plain name: each
  environment has a network of its own (§3).
* Labels: `ferry.managed=true`, `ferry.instance={prefix}`, `ferry.role=service|job|datastore`,
  `ferry.service`, `ferry.deploy`, `ferry.job`, `ferry.datastore`. The engine
  only ever lists/touches containers whose `ferry.instance` equals its prefix.

## 5. Deploy pipeline (ferry-engine)

States: `queued → building → deploying → live` (previous live → `deactivated`);
failures `build_failed` / `deploy_failed`; `canceled`.

1. **Enqueue** (`Engine::deploy`): resolve the source — explicit, else from the
   service: `image` → `DeploySource::Image`; `repo_url` → `Git{branch, commit}`;
   neither → the most recent `Archive` deploy of the service (Invalid error if
   none: "upload code with `ferry up`"). Suspended service → Conflict. Insert the
   deploy (`queued`), cancel older *queued* deploys of the same service
   (`canceled`, error "superseded by dep-…"), wake the service's worker, return.
2. **One worker per service** processes its queue in order; a global semaphore
   of `config.build_concurrency` bounds concurrent builds.
3. **Build** (`building`): Git, Archive and Image deploys first run the
   free-disk check (§14): too little free space fails the deploy
   (`build_failed`) with a message naming the path, the free space and the
   threshold. Reuse deploys (restart, rollback) skip it: they neither build
   nor pull, and must keep working on a host that is short on disk.
   Git/Archive → `Builder::build` with image tag
   `naming.image_tag(name, deploy_id)`, build args = the service's resolved env,
   labels `naming.service_labels`. A Git deploy whose repository is served
   by one of the server's git connections (§18) clones with a token of that
   connection (`BuildSource::Git.credentials`), after `==> Cloning with the
   GitHub account 'octocat'`. Image → `docker.ensure_image` (pull; always
   pull when the tag is `latest`/untagged). Reuse → verify the image exists.
   Record `image`, `commit_sha`, `commit_message` on the deploy (the commit is
   recorded as soon as it is checked out — `BuildEvent::CheckedOut` — so failed
   builds show it too). Pulled images are **pinned**: tagged locally as
   `naming.image_tag(name, deploy_id)`, which becomes `deploy.image` (the
   user's reference stays in `source.image`), so rollbacks are exact even when
   `:latest` moves. Build-time env reaches builds as **BuildKit secrets**
   (`--secret id=KEY,env=KEY`; generated Dockerfiles mount them per `RUN`),
   never as `ARG`s, so values don't end up in the image history.
   A generated Dockerfile's build log says which command the image starts
   and where it comes from (`GeneratedDockerfile.start`): `==> Start
   command: npm start (the "start" script of package.json)` — the service's
   start command, the Procfile, or the runtime's fallback, e.g. `node
   ./dist/index.js (package.json has no "start" script: its "main" file is
   run)`. A command nobody chose is the first thing to look at when an
   instance doesn't stay up.
   Cron jobs stop here: log their limits (`==> Limits: … per run`), mark
   `live`, set `live_deploy_id`, deactivate previous.
4. **Start** (`deploying`): port = `env::choose_port(service.port, user_env,
   build.port_hint, docker.image_exposed_ports(image), config.default_port)`
   for listening services (store it in `deploy.port`); env = `env::container_env(
   env::injected(..), env::resolve_all(store.effective_env, RefContext))`;
   `cmd = ["/bin/sh","-c", start_command]` when a start command is set and the
   runtime is `docker`/`image` (generated Dockerfiles already bake it in);
   restart policy `UnlessStopped`; network + alias; disk volume if configured;
   the resources of §14 (the service's memory / CPU limits captured in the
   launch spec, else the server defaults; pids limit; log rotation), logged
   as `==> Limits: 512 MiB memory, 1 CPU per instance` (plus a
   `==> Warning:` line when the CPU limit was capped at the host's CPUs or
   the memory limit exceeds the host's memory).
   Start `desired_instances()` new containers.
   * **Services with a disk** use *recreate*: stop + remove old containers first.
   * Everything else is *blue/green*: old containers keep serving.
5. **Health check** each new instance, polling every 1s up to
   `config.health_check_timeout_secs`:
   * container exited/dead (or already restarted by Docker) → fail
     immediately, copy its last 50 log lines into the deploy log. The error
     says why: when Docker's `OOMKilled` flag is set,
     `instance ab12cd ran out of memory (limit 512 MiB) — raise the service's memory limit`
     (without a memory limit: killed by the kernel's OOM killer because the
     host ran out of memory); otherwise the exit code, e.g.
     `instance ab12cd crashed (exit code 137: killed by SIGKILL)` — 137 alone
     is no proof of an OOM kill. Docker restarts a crashed instance within
     ~100 ms and then clears `OOMKilled` and the exit code, so for one seen
     running again the engine polls ~3 s for it to be restarting or exited
     again, then reads the container's Docker events since it started
     (`die` with its `exitCode`, `oom`; a bounded query with `until` = now):
     an app that runs a while before each OOM kill is still reported as out
     of memory;
   * exit code 0 is explained (`health::clean_exit`): nothing crashed and
     often nothing was printed, so the error names what ran (read from
     Docker before the instance is removed: its command, a shell wrapper
     shown as its script) and why ending is a failure —
     `instance ab12cd exited with code 0: its command `node ./dist/index.js`
     ended without an error, but a web service must keep running and listen
     on port 10000` — and the failure carries a hint that depends on where
     the command comes from: the service's start command, the image's own
     command (`docker` / `image` runtimes), or picked from the project for a
     service without a start command (then: set the start command of an
     app; create a project that only builds files as a static site).
     Workers are told that what runs and ends belongs in a cron job or a
     one-off job;
   * web/private/static with `health_check_path`: `GET http://127.0.0.1:<host_port><path>`
     with `Host: <default host>` → success on status < 400;
   * without path: TCP connect to `127.0.0.1:<host_port>` succeeds;
   * workers: still running 5s after start.
   Stream new containers' output into the deploy log while waiting.
6. **Swap**: web/static → `routes.set_service_routes(id, config.service_hosts(svc),
   new upstreams)`; immediately mark the deploy `live` (`live_deploy_id`,
   previous live → `deactivated`) — so a crash while draining can't cause an
   outage — then stop (10s grace) and remove old instances. Log
   `==> Your service is live 🎉` and the URL. A cancel after the swap is a
   Conflict ("too late to cancel").
   The deploy's full container spec (image, resolved env, command, port,
   disk, memory / CPU limits) is **snapshotted** when it goes live. The
   reconciler, scale, resume and one-off jobs always start instances from the
   live deploy's snapshot —
   never from current settings/env — so settings and env changes take effect
   only through a deploy or restart (like Render), and a failed env-change
   deploy can't break self-healing.
7. **Failure**: remove new containers, keep old ones serving, status
   `build_failed`/`deploy_failed` with a concise `error`. When the engine
   can tell what to do (a clone the remote refused, §18; an instance whose
   command ended), a `==> Hint: …` line follows the failure line. The
   server log gets one line per failed deploy, at `WARN`, with the same
   content: `deploy failed: <error>` and the fields `service` (its name),
   `deploy`, `status` and `hint` (`-` when there is none); canceled deploys
   are logged at `INFO`. The app's own output stays in the deploy log.
8. **Cleanup**: keep the newest `config.keep_images` images of this service
   (never the live one; only images whose repo is `naming.image_repo(name)` —
   never delete pulled public images); delete scratch dirs.
9. **Cancel**: queued → canceled at once; building → cancel token (builder
   kills `docker build`); deploying → remove new containers. Terminal → Conflict.

Log conventions (deploy log): system lines start with `==> ` (e.g.
`==> Cloning from https://github.com/a/b (branch main)`,
`==> Using Dockerfile at ./Dockerfile`,
`==> Start command: npm start (the "start" script of package.json)`,
`==> Build successful 🎉`,
`==> Limits: 512 MiB memory, 1 CPU per instance`, `==> Starting 2 instance(s)`,
`==> Health check passed`, `==> Your service is live 🎉`).

## 6. Reconciler (ferry-engine)

Runs at boot (synchronously, before the proxy serves) and every 10s, and on
demand after scale/suspend/resume:

* per service (skipping services with an in-flight deploy in the *deploying*
  phase): containers labelled with the service → keep running containers of
  the live deploy up to `desired_instances()`; remove exited/dead ones and
  extras; start missing instances (same spec as the deploy); remove containers
  of non-live deploys.
* routes: suspended → `set_service_suspended`; otherwise running live
  containers that accept TCP connections → `set_service_routes` (empty list →
  proxy 503). Remove routes of deleted services (keep `__dashboard`).
* datastores: ensure container exists & running (volumes keep data). A
  container created here gets the row's limits; limits are not re-applied
  to existing containers (only `PATCH /api/v1/datastores/{id}` does that).
* orphans: containers with our `ferry.instance` label whose service/datastore
  no longer exists → remove. Job containers of finished/unknown jobs → remove.
* boot only: deploys still `queued/building/deploying` → `build_failed` /
  `deploy_failed` with error "interrupted by server restart"; jobs still
  `pending/running` → `failed`.

Next to the loop, an **OOM watcher** (spawned at engine start) follows
Docker's `oom` events for this server's containers (`type=container`,
`event=oom`, `label=ferry.instance=<prefix>`) and logs each kill as a
server-log warning naming the instance / job / datastore, its owner and the
limit it hit, e.g. `instance a1b2c3 of service 'web' ran out of memory (limit
512 MiB) — raise the service's memory limit`. After a reconnect it replays
the events it missed (`since=<secs>.<nanos>`). It uses events rather than the
reconcile pass because Docker clears a container's `OOMKilled` flag as soon
as the restart policy runs it again (on Docker Desktop, immediately), so
polling would miss most kills. Nothing is written to the service's runtime
log (runtime logs are Docker's container logs).

## 7. Jobs & cron

* Scheduler ticks every ~15s; for each non-suspended cron job with a live
  deploy, `Schedule::fires_between(last_tick, now)` → `run_job(Schedule)`.
  Missed runs while the server was down are skipped. If a previous run of the
  same service is still running, skip (log at info).
* A job run: container `naming.job_container`, labels `naming.job_labels`,
  image = live deploy image, cmd = `sh -c <command>` (override, else service
  start command, else image default), env like the service (no `PORT`),
  network joined (reaches datastores / private services), no published port,
  restart `No`, the live deploy's resources (§14: the service's memory / CPU
  limits from the live launch spec — each run gets its own, on top of the
  instances' — plus the pids limit and log rotation; capping / memory
  warnings go to the job log). Output streamed into `logs/jobs/<id>.log`;
  status `running` → `succeeded` (exit 0) / `failed` (`error`: `exited with
  code N`, or `the job ran out of memory (limit 64 MiB) — raise the service's
  memory limit` when Docker's `OOMKilled` flag is set); container removed
  after.
* `run_job` on non-cron services requires `command`; needs a live deploy.
  One-off jobs mount the service's disk.

## 8. Datastores

* Postgres: image `postgres:{version}-alpine`, env `POSTGRES_USER`,
  `POSTGRES_PASSWORD`, `POSTGRES_DB`; volume at `/var/lib/postgresql/data`;
  ready when `pg_isready -U <user> -d <db>` (exec) exits 0.
* Redis: image `redis:{version}-alpine`, cmd `redis-server --requirepass <pw>
  --appendonly yes`; volume at `/data`; ready when `redis-cli -a <pw> ping` → `PONG`.
  Its entrypoint is a small `sh -c` script (`REDIS_START` in
  `ferry-engine/src/datastores.rs`) that reads the container's memory limit
  from its cgroup (`memory.max`, else cgroup v1's `memory.limit_in_bytes`) on
  every start, appends `--maxmemory <3/4 of it>` (none when unlimited), then
  runs the image's own `docker-entrypoint.sh` (which drops root). Over
  `maxmemory` Redis refuses writes (`OOM command not allowed`, Redis's
  default `noeviction` policy) instead of the kernel killing it — and killing
  it again while it replays an append-only file that no longer fits; the
  other quarter is headroom for the AOF rewrite's fork, client buffers and
  fragmentation.
* Publish internal port on `datastore_bind_ip:host_port`; alias = name;
  restart `UnlessStopped`. Status `creating → available | failed` (error set).
* Resources (§14): the container is created with the row's memory / CPU
  limits (else the server defaults), the pids limit and log rotation;
  capping / memory warnings go to the server log (datastores have no log of
  their own). The free-disk check runs before a **new** datastore's volume
  and container are created (its volume doesn't exist yet; checked before
  the volume is created, so a retry still counts as new), and before an
  image pull; recreating the container of an existing datastore whose image is
  present (it is dead, was removed, can't be started...) needs no space and
  is not checked, so the reconciler still heals it on a full disk. A
  container OOM-killed while starting fails provisioning at once with
  `the postgres container ran out of memory (limit 256 MiB) — raise the datastore's memory limit`.
  The failed container stays (`unless-stopped`: Docker keeps restarting it)
  and the reconciler's retry keeps it.
* Provisioning that keeps an existing container (running, restarting, or a
  stopped one it starts) first applies the row's limits to it when they
  differ from the container's configured `Memory` / `NanoCpus` (a quota of
  every host CPU counts as none): limits raised while the datastore was
  `failed` — the advice of the OOM message above — reach the container
  (a restarting one gets them for its next start). A failed update there is
  a server-log warning, not a provisioning failure.
* Limits change **in place**: `Engine::update_datastore_limits` applies the
  row's limits to the datastore's container with `docker update` (no
  restart; lowering memory below what it uses can get it killed), whatever
  the datastore's status; Redis also gets `CONFIG SET maxmemory` (3/4 of the
  new limit; best effort, a Redis that isn't running gets it from its start
  script). No container yet (or not ours, or dead / being removed: it is
  recreated with the row's limits) → Ok; container removed meanwhile → Ok;
  datastore being deleted → Conflict; any other Docker failure →
  `Error::Docker("changing the limits of the <kind> container failed: …")`,
  password redacted. It doesn't take the datastore's lock (a PATCH must not
  wait behind a provisioning that can take a minute): applying limits —
  here, and in provisioning right after it creates or keeps a container —
  reads the row and runs `docker update` under a short per-datastore
  *limit* lock (`datastore_limit_locks`), so of two concurrent applies the
  later one always applies the newest row.
* Docker can't *remove* a memory or CPU limit with `docker update` (`Memory`
  / `NanoCpus` 0 mean "unchanged", negative values are rejected), so
  `Docker::update_limits` spells "no limit" (e.g. a server default of 0) as
  a limit nothing reaches: memory and swap 4e18 bytes (`NO_MEMORY_LIMIT` in
  `ferry-docker`; inspect reports any limit from 1 EiB up as none) and a CPU
  quota of all the host's CPUs (read from `docker info`; inspect reports it
  as is). `PidsLimit: -1` does remove the pids limit.
* Delete: remove container + volume, then the row.
* A new datastore never adopts a pre-existing volume of the same name (error
  instead). Readiness probes pass secrets via the exec environment
  (`REDISCLI_AUTH`), never argv; passwords never appear in logs or errors.

## 9. Logs

* Deploy logs → `logs/deploys/<deploy_id>.log`; job logs → `logs/jobs/<job_id>.log`;
  one JSON `LogLine` per line.
* `deploy_logs(id, follow)` / `job_logs`: replay the stored lines; with
  `follow` and the deploy/job still active, continue with new lines (no gaps,
  no duplicates) and end when it reaches a terminal state.
* Runtime logs: `docker.logs` of each current container, merged; `instance`
  = last 6 chars of the container name.
* The server's own log (§22): what ferryd logs, its last 2,000 lines kept
  in memory (`ServerLogLine`), not in a file.
* API streams as **SSE**: `event: log` + `data: <LogLine JSON>`; finite streams
  end with `event: end` + an empty `data:` line (so EventSource dispatches it).
  Keep-alive comments every 15s. All streams end when the server shuts down.

## 10. HTTP API (`ferry-api`)

Auth (§20): every `/api/*` request — except the OpenAPI document, Swagger
UI and the public `/api/v1/auth` calls below — and `GET /metrics` (§22)
carry an API token as
`Authorization: Bearer <token>` (GET requests may use `?access_token=<token>`
instead: EventSource can't set headers) or the dashboard's session cookie.
The account's own operations (`/api/v1/auth/...`) only take the session.
Errors: `ApiErrorBody` with `Error::status()`. `{id}` = id or name. On
the routes of one service or datastore (`/api/v1/services/{id}/…`,
`/api/v1/datastores/{id}`) a name is looked up in the environment of
`?environment=` (`ScopeQuery`, an environment id or name; omitted:
`production`, so a client older than environments keeps working) — names
are unique in an environment only (§23). An id finds its resource in any
environment, unless `environment` names another (404); an unknown
environment is a 404 (`lookup.rs`). A name looked up in `production` that
only other environments use answers a 404 that names them: `service 'shop'
not found in environment 'production' (environment 'staging' has one):
name its environment, e.g. --environment staging in the CLI or
?environment=staging in the API`. JSON bodies; 404 JSON for unknown `/api`
routes (behind the authentication, like every `/api` path).

**OpenAPI.** Every handler carries a `#[utoipa::path]` (method, path, tag,
params, bodies, responses with `ApiErrorBody` errors); `openapi::ApiDoc`
(`#[derive(OpenApi)]`, OpenAPI **3.1**) gathers them with every DTO schema,
two security schemes — `bearer` (an API token) and `session` (the
session cookie) — either of which every `/api/v1` operation and
`GET /metrics` requires, except the account's (`session` only) and the public ones (none,
like `/healthz`, the webhooks and the document), and one tag per resource. It is
served at `GET /api/openapi.json`, and Swagger UI (`utoipa-swagger-ui`, assets
vendored into the binary: works offline, no validator call) at `/api/docs`;
both without auth, and outside the authenticating API router so neither
fallback can shadow them. `tests/openapi.rs` keeps one authoritative list of
routes and checks that the document, the router and `lib.rs` agree.

| Method & path | Body → Response |
|---|---|
| `GET /healthz` | `ok` (no auth) |
| `GET /` (and any other non-API path) | the web client (§13; SPA fallback, no auth) |
| `GET /api/openapi.json` | the OpenAPI 3.1 document (no auth) |
| `GET /api/docs` | Swagger UI (no auth; redirects to `/api/docs/`, its **Authorize** takes the API token) |
| `GET /api/v1/auth/status` | `AuthStatus` `{setup_required, auth, user}` (no auth): is there an account, and how this request is authenticated (`session`, `token`, or `null` — wrong credentials count as none) |
| `POST /api/v1/auth/setup` | `SetupAccount` `{email, password, code}` → 201 `AuthStatus` + the session cookie (no auth; only while the server has no account). 403 `invalid_setup_code`, 409 when the account exists, 429 `too_many_attempts` |
| `POST /api/v1/auth/login` | `Login` `{email, password}` → `AuthStatus` + the session cookie (no auth). 401 `invalid_credentials`, 429 `too_many_attempts` |
| `POST /api/v1/auth/logout` | 204, ends the session of the cookie and clears it (no auth: fine without a session) |
| `POST /api/v1/auth/password` | `ChangePassword` `{current_password, new_password}` → 204; the other sessions end. 401 `invalid_credentials` |
| `GET /api/v1/auth/sessions` | `[SessionView]` `{id, user_agent, created_at, last_used_at, expires_at, current}`, the last used first |
| `DELETE /api/v1/auth/sessions/{id}` | 204 (its own: also clears the cookie) |
| `GET /api/v1/auth/tokens` | `[ApiTokenView]` `{id, name, hint, created_at, last_used_at, expires_at}`: never a token |
| `POST /api/v1/auth/tokens` | `CreateApiToken` `{name, expires_in_days?}` → 201 `CreatedApiToken` `{token, api_token}`: the only time the token is shown |
| `DELETE /api/v1/auth/tokens/{id}` | 204 |
| `POST /api/v1/auth/cli` | `StartCliLogin` `{name?}` → 201 `CliLoginStarted` `{id, code, secret, expires_in, interval}` (no auth): a `ferry login` asks to be connected. 409 while the server has no account |
| `GET /api/v1/auth/cli/{id}` | `CliLoginView` `{id, name, code, status, created_at, expires_at}`: what the approval page shows |
| `POST /api/v1/auth/cli/{id}/approve` · `/deny` | `CliLoginView`; approving creates the API token the terminal collects |
| `POST /api/v1/auth/cli/{id}/token` | `CliLoginPoll` `{secret}` → `CliLoginResult` `{status, token?}` (no auth): `pending`, `denied`, or `approved` with the token, once. 401 for another secret, 404 once expired or collected |
| `GET /api/v1/info` | `ServerInfo` (including `base_domain`, the `default_domain` service URLs are shown with (§21), the default limits `default_memory_limit_mb` / `default_cpu_limit`, 0 = unlimited, the Docker host's `docker_cpus` / `docker_memory_bytes`, `null` when unknown, `github_webhook_enabled` — `/hooks/github` takes deliveries: a connected GitHub account's app has a webhook (§18), or the server has a webhook secret — and `github_webhook_secret_set`, the second case alone) |
| `GET /api/v1/server/metrics` | `ServerMetrics` `{at, host, containers, requests}` (§22): how busy the machine is right now — `HostMetrics` `{cpu_percent, cpu_count, memory_used_bytes, memory_total_bytes, disks, network_rx_bytes_per_sec, network_tx_bytes_per_sec}`, each `DiskMetrics` `{mount_point, used_bytes, total_bytes, read_bytes_per_sec, write_bytes_per_sec}` — and every running service instance and datastore, `ContainerMetrics` `{kind, id, name, instance, cpu_percent, memory_bytes, memory_limit_bytes, cpu_limit}`, the busiest first — and what the proxy answered in its last reading (10 s), `RequestMetrics` `{target, name, requests_per_sec, status_2xx, status_3xx, status_4xx, status_5xx, p50_ms, p95_ms}` per target that had requests: the services busiest first, then `dashboard` and `unrouted` (`engine.server_metrics`). A value that can't be read is `null`; `containers` is `null` when Docker does not answer. Takes about a second |
| `GET /api/v1/server/metrics/history?range=1h\|6h\|24h` | `MetricsHistory` `{range, step_seconds, from, to, host, containers, requests, request_targets}` (§22): the readings ferryd keeps (one every 10 s, 24 hours), averaged into steps of 10 / 60 / 240 s — 360 at most — oldest first, a step without a reading left out. `HostPoint` `{at, cpu_percent, memory_used_bytes, memory_total_bytes, disk_read_bytes_per_sec, disk_write_bytes_per_sec, network_rx_bytes_per_sec, network_tx_bytes_per_sec}`; the 5 containers whose CPU peaked highest, `ContainerSeries` `{kind, id, name, instance, points: [ContainerPoint {at, cpu_percent, memory_bytes}]}`; the services' requests together, `RequestPoint` `{at, seconds, requests_per_sec, status_2xx, status_3xx, status_4xx, status_5xx, p50_ms, p95_ms}` for every step ferryd ran in and stored requests for (zeros without a request; `seconds` less than the step for the last one, still filling), and each target over the range, `RequestMetrics` (`engine.metrics_history`). `range` defaults to `1h`; any other value is a 400 |
| `GET /api/v1/server/logs?tail=&follow=&level=` | SSE (§22): the server's own log, the last 2,000 lines it keeps in memory (`tail`: the last N at the level asked, all by default), then with `follow` each new one. `event: log` + `ServerLogLine` `{ts, level, target, message, fields}`; `level` (`error` / `warn` / `info` / `debug`, the default) keeps that level and above, any other value is a 400; `event: skipped` + `{"count": N}` where a follower more than 1,024 lines behind missed N lines; without `follow`, `event: end` after the recent lines |
| `GET /metrics` | the server's numbers in the Prometheus text format 0.0.4 (`text/plain; version=0.0.4; charset=utf-8`, §22), for a Prometheus scrape job: the host and the containers of ferryd's last reading (10 s; left out after 30 s) and the proxy's request counters since ferryd started (`engine.metrics_snapshot()`: never a new reading, never Docker). At the root, where Prometheus looks by default, behind the same authentication as `/api/v1` (401 without) |
| `GET /api/v1/events` | SSE change feed: `event: ready` (`data: {}`) once the feed watches the store (refetch after it), then `event: change` with `ChangeEvent` `{kind, id, service_id, action}` — `kind` ∈ `service`/`deploy`/`datastore`/`env_group`/`job`/`git_connection`/`domain`/`environment`, `action` ∈ `created`/`updated`/`deleted`, `service_id` set for services (own id), deploys and jobs; a lagging subscriber gets `{kind:"all", id:"*", service_id:null, action:"resync"}` (refetch everything). The store is polled every second while someone listens and nudged after every API/webhook write |
| `GET /api/v1/services?environment=` | `[ServiceView]` (`environment`: only those of one, by id or name; 404 for an unknown one) |
| `POST /api/v1/services` | `CreateService` → 201 `ServiceView` (in `environment`, by id or name, default `production`: 400 for an unknown one; queues a `create` deploy when it has a repo/image, unless `deploy:false`) |
| `GET /api/v1/services/{id}` | `ServiceView` |
| `PATCH /api/v1/services/{id}` | `UpdateService` → `ServiceView` (instances → `engine.scale`, suspended → `engine.suspend/resume`, custom_domains → `engine.refresh_routes`; the rest is stored — `memory_limit_mb` / `cpu_limit` too, `0` = back to the server default: they apply with the next deploy or restart, the PATCH doesn't redeploy) |
| `DELETE /api/v1/services/{id}?force=` | 204 (`engine.delete_service`); 409 listing the referencing services when other services reference it via `${{service.…}}`, unless `force=true` |
| `GET /api/v1/services/{id}/status` | `RuntimeStatus` (per instance: CPU / memory usage, the container's configured `memory_limit_bytes` / `cpu_limit` — `null` = unlimited —, `oom_killed`, `exit_code`) |
| `GET /api/v1/services/{id}/logs?follow=&tail=` | SSE |
| `POST /api/v1/services/{id}/restart` | 202 `Deploy` |
| `POST /api/v1/services/{id}/suspend` · `/resume` | `ServiceView` |
| `POST /api/v1/services/{id}/scale` | `ScaleRequest` → `ServiceView` |
| `POST /api/v1/services/{id}/rollback` | `RollbackRequest` → 202 `Deploy` (only to deploys that went live) |
| `POST /api/v1/services/{id}/deploy-hook/rotate` | → `ServiceView` with a new `deploy_hook_path` (old URL stops working) |
| `GET /api/v1/services/{id}/deploys?limit=20` | `[Deploy]` newest first |
| `POST /api/v1/services/{id}/deploys` | `TriggerDeploy` → 202 `Deploy` |
| `POST /api/v1/services/{id}/deploys/upload?clear_cache=` | raw `.tar.gz` body (≤ 512 MiB) saved to `uploads/<new id>.tar.gz` → 202 `Deploy` (trigger `upload`, source `Archive`) |
| `GET /api/v1/deploys/{deploy_id}` | `Deploy` |
| `POST /api/v1/deploys/{deploy_id}/cancel` | `Deploy` |
| `GET /api/v1/deploys/{deploy_id}/logs?follow=` | SSE |
| `GET /api/v1/services/{id}/env` | `[EnvVar]` |
| `PUT /api/v1/services/{id}/env?restart=` | `ReplaceEnv` → `[EnvVar]` |
| `PATCH /api/v1/services/{id}/env?restart=` | `PatchEnv` → `[EnvVar]` (`restart=true` → `engine.restart(EnvChange)` if live) |
| `POST /api/v1/services/{id}/env-groups` | `LinkEnvGroup` → `ServiceView` |
| `DELETE /api/v1/services/{id}/env-groups/{group}` | `ServiceView` |
| `GET /api/v1/services/{id}/domains` | `[String]` custom domains |
| `POST /api/v1/services/{id}/domains` | `DomainRequest` → `[String]` (validated, unique across services, not a default host under any domain of the server) |
| `DELETE /api/v1/services/{id}/domains/{domain}` | `[String]` |
| `GET /api/v1/domains` | `[DomainView]` (§21): the domains services are served under, the default one first. `DomainView` = the `Domain` (`id`, `name`, `source`, `status`, `is_default`, `checks`, `created_at`, `verified_at`, `checked_at`) + `local`, `served`, `records` (the DNS records to create) and `url_pattern` (`https://<service>.example.com`) |
| `POST /api/v1/domains` | `ConnectDomain` `{name}` → 201 `DomainView`, `pending` (a local name: `active`). 400 for a URL, a wildcard, an address, or past 20 connected domains; 409 when it is connected already, is the base domain, or would put a service on a hostname that is taken |
| `GET /api/v1/domains/{id}` | `DomainView` |
| `PATCH /api/v1/domains/{id}` | `UpdateDomain` `{is_default: true}` → `DomainView`: the default domain. 409 while the domain is not served; 400 for `false` (make another one the default) |
| `POST /api/v1/domains/{id}/verify` | `DomainView` after a verification made now (`engine.verify_domain`); a local domain is returned as it is |
| `DELETE /api/v1/domains/{id}` | 204: services stop being served under it; the default goes back to the base domain. 409 for the base domain (`source: config`) |
| `GET /api/v1/certificates` | `[CertificateView]` `{host, service, state, expires_at, error, retry_at}`: every routed hostname — the dashboard's (`service: null`), then each service's — with the state of its certificate: `issued`, `issuing`, `pending`, `failed`, `local`, or `disabled` without HTTPS |
| `GET /api/v1/services/{id}/jobs?limit=20` | `[JobRun]` |
| `POST /api/v1/services/{id}/jobs` | `RunJobRequest` → 202 `JobRun` |
| `GET /api/v1/jobs/{job_id}` | `JobRun` |
| `POST /api/v1/jobs/{job_id}/cancel` | `JobRun` (`canceled`); 409 when it already finished |
| `GET /api/v1/jobs/{job_id}/logs?follow=` | SSE |
| `GET /api/v1/datastores?environment=` | `[DatastoreView]` (`environment` as for services) |
| `POST /api/v1/datastores` | `CreateDatastore` → 201 `DatastoreView` (row `creating` in `environment`, default `production`, with its optional `memory_limit_mb` / `cpu_limit`, then `engine.provision_datastore`) |
| `GET /api/v1/datastores/{id}` · `DELETE ?force=` | `DatastoreView` · 204 (409 while referenced, unless `force=true`) |
| `PATCH /api/v1/datastores/{id}` | `UpdateDatastore` `{memory_limit_mb?, cpu_limit?}` → `DatastoreView`. Stores the limits (`0` = back to the server default; an omitted field keeps its value) under the datastore's row lock, then `engine.update_datastore_limits` applies them to its container in place, without a restart, whatever the status (also when nothing changed, so re-sending retries a failed apply): a `failed` datastore's container may still be there, restarting with the old limits, and the retry keeps it (§8); one without a container yet gets them when it is created. A failed apply after the save → the engine's error prefixed `limits of 'NAME' saved, but applying them to its container failed: ` (502 for Docker errors, 409 while the datastore is being deleted) |
| `GET /api/v1/environments` · `POST` | `[EnvironmentView]`, `production` first · `CreateEnvironment` `{name}` → 201 `EnvironmentView` (§23: the row, then `engine.create_environment` makes its network — a failure there removes the row, 502). `EnvironmentView` = the `Environment` (`id` `env-…`, `name`, `created_at`) + `services`, `datastores` (names), `url_pattern` (`https://<service>.staging.example.com`) and `dns`: per domain of the server that is not local, `EnvironmentDns` `{domain, wildcard, records}` — the `*.staging` records (`DnsRecord`) its services need; none for `production` |
| `GET /api/v1/environments/{id}` · `DELETE` | `EnvironmentView` · 204 (`engine.delete_environment` removes its network, then the row); 409 for `production`, or while it holds services or datastores (listed) |
| `GET /api/v1/env-groups` · `POST` | `[EnvGroupView]` · `CreateEnvGroup` → 201 `EnvGroupView` |
| `GET /api/v1/env-groups/{id}` · `DELETE ?force=&restart=` | `EnvGroupView` · 204 (409 while linked, unless `force=true`; `restart=true` restarts the linked live services) |
| `PUT` / `PATCH /api/v1/env-groups/{id}/env?restart=` | `ReplaceEnv` / `PatchEnv` → `EnvGroupView` (restart linked live services) |
| `GET /api/v1/git/connections` | `[GitConnectionView]` (§18; no secret is ever returned, of a personal token only `token_hint`). `status` is `pending` for an authorization that was started and not finished |
| `POST /api/v1/git/authorize` | `AuthorizeGit` `{provider?, base_url?, connection_id?, redirect_uri, organization?, client_id?, client_secret?}` → `GitAuthorization` `{status, url, method, fields, connection}`: where to send the browser (`status: redirect`; `method: post` = submit a form with `fields`), or the connection when nothing is left to do (`status: connected`). GitHub: the page that registers the server's GitHub App from a manifest. GitLab: the page where the account authorizes the server's OAuth application — 400 `git_application_required` until its `client_id` / `client_secret` were given once. `connection_id` resumes a pending connection or authorizes one again. 400 `git_authorization_rejected`, 502 `git_provider_unavailable` |
| `POST /api/v1/git/callback` | `GitCallback` `{state, code?, installation_id?, setup_action?, error?, error_description?}` — the query parameters the provider sent the browser back with → `GitAuthorization`: the next page (GitHub: install the app that was just registered) or the connection. A `state` works once, for an hour; without one, an `installation_id` re-reads that installation. 400 for an unknown `state`, 400 `git_authorization_rejected` when the provider or the user refused, 502 `git_provider_unavailable` |
| `POST /api/v1/git/connections` | `ConnectGit` `{provider, token, base_url?}` → 201 `GitConnectionView`: the way without a browser — asks the provider whose token it is, then stores it. 200 when that account was already connected (the token replaces what it had). 400 `git_authorization_rejected` when the provider rejects the token, 502 `git_provider_unavailable` when it can't be reached |
| `GET /api/v1/git/connections/{id}` · `DELETE ?force=` | `GitConnectionView` · 204 (409 while it clones the repository of services, unless `force=true`: they are cloned without credentials from then on). `{id}` is the id only |
| `GET /api/v1/git/connections/{id}/repositories` | `GitRepositoryList` `{repositories, truncated}`: what the connection can read, most recently updated first, asked from the provider on every call (at most 1000). 409 `git_authorization_rejected` when the connection is pending or the provider no longer accepts its authorization, 502 `git_provider_unavailable` |
| `GET /api/v1/git/branches?repo_url=` | `GitBranches` `{default_branch, branches, connection_id}`: the branches of any repository a service can deploy from, read from its remote (`git ls-remote`, 20 s) the way a deploy would clone it; the default branch first, then by name. 400 for a malformed URL, 502 `git_remote_unreachable` |
| `POST /api/v1/blueprints/apply` | `ApplyBlueprint` JSON, or raw YAML (`Content-Type: application/yaml` / `text/yaml`, `?dry_run=`) → `BlueprintResult` |
| `GET\|POST /hooks/deploy/{service_id}?key=` | 202 minimal deploy summary (trigger `deploy_hook`, credentials redacted); service **id** only; unknown id or wrong key → the same 401 (no enumeration) |
| `POST /hooks/github` | GitHub webhook. A delivery is signed with the webhook secret of a GitHub App registered for this server (§18: nothing was set up on the repository) or with the server's `github_webhook_secret` (a webhook added to a repository by hand); 404 while neither exists; verify `X-Hub-Signature-256` against each of them (HMAC-SHA256, constant-time) → 401; `ping` → 200; `push` → deploy (trigger `webhook`, commit = `after`) every service with `auto_deploy`, matching `git::normalize_repo_url` of `repository.clone_url`/`ssh_url`/`html_url`, and `refs/heads/<branch>`; deleted-branch pushes ignored → 200 `{"deploys": [...]}` |

Name rules: `validate::resource_name` for services/datastores (names shared
between both and unique in their environment — `Store::name_taken_in`, a
unique index on `(environment, name)` —, another environment may use the
same ones; id-shaped names are rejected) and environments (`validate::environment_name`, the
same rules), `validate::env_group_name`,
`validate::env_vars` (32 KiB per value, 256 KiB per owner, also checked on
the merged service + linked groups). Resource limits (`memory_limit_mb` /
`cpu_limit` on `CreateService`, `UpdateService`, `CreateDatastore`,
`UpdateDatastore`) are checked by `resources::validate` — 16 MiB to 1 TiB,
0.01 to 512 CPUs — with the CPU value rounded to 0.01; on create, an omitted
limit or `0` means the server default, as on PATCH. Request bodies reject
unknown fields.
Git inputs are validated up front (`validate::repo_url` — absolute local
paths only —, `branch`, `commit`). Switching a service between git and image
requires clearing the other source in the same PATCH. A service names no
git connection: its repository is cloned with the connection of the server
that serves `repo_url` (§18). Cron jobs always have
exactly 1 instance. Writes to one service are serialized, and the claims
of hostnames — custom domains and the server's domains (§21) — are
globally serialized. Creating and deleting environments takes the names
lock too, so nothing is created in an environment being deleted. A
service's or datastore's environment is picked on create and never changes
(`UpdateService` has no such field). GitHub webhooks also accept form-encoded
deliveries and ignore replayed payloads.

## 11. Blueprints (`ferry.yaml` / `render.yaml`)

Render's schema (camelCase), a pragmatic subset:

```yaml
envVarGroups:            # [{name, envVars: [{key, value} | {key, generateValue: true}]}]
databases:               # Postgres: {name, databaseName?, user?, postgresMajorVersion?, plan?, memoryLimit?, cpuLimit?}
services:
  - type: web|pserv|worker|cron|static|redis|keyvalue   # web + runtime: static → static site
    name: api
    plan: standard                         # → memory / CPU limits (see below)
    memoryLimit: 1G                        # Ferry extension: overrides the plan's memory (1G, 512M, or MiB)
    cpuLimit: 500m                         # Ferry extension: overrides the plan's CPU (0.5, 2, or millicores)
    runtime: docker|image|node|python|go|rust|ruby|static   # legacy key `env` accepted
    repo: https://github.com/org/repo      # or a local path
    branch: main
    rootDir: ./api
    dockerfilePath: ./Dockerfile
    dockerCommand: ./start.sh              # → start_command
    buildCommand: npm ci && npm run build
    startCommand: npm start
    staticPublishPath: ./dist              # → publish_dir
    image: { url: nginx:alpine }           # or a plain string
    port: 3000                             # Ferry extension
    healthCheckPath: /healthz
    numInstances: 2
    autoDeploy: true
    schedule: "*/5 * * * *"
    disk: { name: data, mountPath: /var/data, sizeGB: 1 }
    domains: [app.example.com]
    envVars:
      - { key: NODE_ENV, value: production }
      - { key: SECRET, generateValue: true }       # only generated if not already set
      - { key: DB_URL, fromDatabase: { name: app-db, property: connectionString } }
      - { key: REDIS_URL, fromService: { type: redis, name: cache, property: connectionString } }
      - { key: API_HOST, fromService: { type: pserv, name: api, property: hostport } }
      - { key: TOKEN, fromService: { type: web, name: api, envVarKey: TOKEN } }   # copied at apply time
      - { fromGroup: shared-settings }
      - { key: STRIPE_KEY, sync: false }            # left for the user to set → warning
```

* `fromDatabase` / `fromService` compile to `${{datastore.NAME.PROP}}` /
  `${{service.NAME.PROP}}` references (resolved at container start).
  Render properties map: `connectionString`, `host`, `port`, `user`,
  `password`, `database`, `hostport`.
* `redis` / `keyvalue` services create Redis datastores.
* Unknown / unsupported keys (`region`, `scaling`, `previews`, …) are
  ignored with a warning, never an error.
* **`plan` → resource limits** (`ferry_api::blueprint::plans`; names are
  case-insensitive and multi-word plans accept any separator: `pro plus`,
  `Pro_Plus`, `pro-plus`, `proplus`):

  | entry | plan → memory / CPU |
  |---|---|
  | web, pserv, worker, cron | `free`, `starter` → 512 MiB / 0.5 CPU · `standard` → 2 GiB / 1 · `pro` → 4 GiB / 2 · `pro plus` → 8 GiB / 4 · `pro max` → 16 GiB / 4 · `pro ultra` → 32 GiB / 8 |
  | Postgres (`databases`) | `<tier>-<size>` with tier `basic`, `pro` or `accelerated` (`basic-256mb`, `basic-1gb`, `pro-4gb`, `accelerated-16gb`) → that memory (a unit is required, and it must be a valid limit); legacy `free`, `starter` → 256 MiB · `standard` → 1 GiB · `pro` → 4 GiB · `pro plus` → 8 GiB. CPU: not set |
  | Key Value (`redis` / `keyvalue`) | `free`, `starter` → 256 MiB · `standard` → 1 GiB · `pro` → 5 GiB · `pro plus` → 10 GiB. CPU: not set |
  | static sites | `plan` ignored silently (Render has no plans for them); `memoryLimit` / `cpuLimit` still apply, since Ferry runs them in containers |

  Render's `free` plan is 0.1 CPU; Ferry gives `free` and `starter` 0.5
  CPU, because on your own server a tenth of a core only makes a service
  slow (builds of interpreted apps, startup, health checks) and frees
  nothing the host would otherwise use. An unknown plan is a warning
  (`service 'x': ignoring unknown plan 'y' (known plans: …); set
  memoryLimit / cpuLimit instead`) and sets nothing.
* **`memoryLimit` / `cpuLimit`** (Ferry extensions, parsed with
  `resources::parse_memory_mb` / `parse_cpus`) override the plan key by key:
  `plan: pro` + `memoryLimit: 1G` = 1 GiB / 2 CPUs. `0` = explicitly the
  server default. A malformed value is an error naming the entry
  (`service 'a': 'memoryLimit': invalid memory size 'lots' …`), and so is a
  non-zero `cpuLimit` that rounds to 0 (`4m`, `0.004`: `parse_cpus` refuses
  it rather than returning 0, the server default); an out-of-range one fails
  planning with the validator's message. Either way nothing is written.
* **Omitted limits keep the current ones**: an existing service or
  datastore whose entry has no `plan`, `memoryLimit` or `cpuLimit` keeps
  its limits (like `numInstances` and `domains`: limits are often tuned
  outside the blueprint, and re-applying must not silently reset them); a
  new resource gets the server default. Limit changes appear in the
  `changes` of dry runs and applies: `memory_limit: 512 MiB → 2 GiB`,
  `cpu_limit: (server default) → 2 CPUs`.
* Apply order: env groups → datastores (create + provision) → services.
  Nothing is ever deleted. Existing resources are updated in place; the
  result lists `create` / `update` (with human-readable `changes`) /
  `unchanged`. After applying: new services with a source get a
  `blueprint` deploy; updated services whose build/deploy settings changed get
  a deploy; services whose resource limits (or cron command) changed but
  need no rebuild get a restart (trigger `restart`, when live or with a
  deploy in flight; a suspended live service gets a warning to resume and
  restart it instead);
  services whose only changes are env vars get a restart (if live).
  Existing datastores whose limits changed get action `update`: the row is
  written under the locks, then, once they are released,
  `engine.update_datastore_limits` applies them in place, whatever the
  datastore's status (§8; a failure becomes a warning). Blueprint applies
  also take the row locks of the existing datastores they name.
  Services with neither repo nor image produce a warning ("deploy with `ferry up <name>`").
* A blueprint applies to `production` (§23): its entries are created there,
  update what is there, and their references resolve there. Another
  environment's services and datastores of the same names are left alone
  (their custom domains still count as taken). Render's
  `projects[].environments[]` stay flattened (with a warning).
* Blueprints don't mention git connections (§18): a service's `repo` is
  cloned with the connection of the server that serves it, like any other
  service's.
* `dry_run: true` computes the same result without writing anything.

## 12. CLI (`ferry`)

Every command that names a service or datastore takes `--environment ENV`
(id or name): the environment its name is looked up in (`?environment=`,
§10), production when omitted — a script written before environments keeps
deploying production's `api`. `create`, `up` and `db create` also create in
it; the commands Ferry suggests afterwards carry it
(`ferry restart api --environment staging`).

Config: `~/.config/ferry/config.json` `{server, token}` (0600), written by
`ferry login`. Overrides:
`--server/--token` flags, `FERRY_SERVER`/`FERRY_TOKEN` env. Global `--json`
prints raw API JSON. Tables are aligned plain text; colors only on a TTY and
never with `NO_COLOR`. Exit code 1 with the API error message on failure.

```
ferry login [--server URL] [--no-browser]   # approved in the dashboard (§20): prints a page and a code,
      # opens the page, polls until it is answered, then verifies (/api/v1/info) and saves the token it got
ferry login --server URL --token TOKEN     # (or FERRY_TOKEN) verifies and saves a given token: CI, no browser
ferry info                                 # incl. default limits and the Docker host's CPUs / memory
ferry services | ferry ls [--environment ENV]      # an ENVIRONMENT column once one is not production
ferry create NAME [--environment ENV] [--type web|pserv|worker|cron|static] [--repo URL] [--branch B] [--image IMG]
             [--runtime R] [--root-dir D] [--dockerfile P] [--build-cmd C] [--start-cmd C]
             [--publish-dir D] [--port N] [--health PATH] [--instances N] [--schedule CRON]
             [--disk MOUNT] [--domain D]... [--memory SIZE] [--cpu CPUS] [--env K=V]... [--env-group G]...
             [--no-auto-deploy] [--no-deploy] [--follow]
      # --memory 512M|1G|1.5G|<MiB>, --cpu 0.5|2|500m: limits of each instance and job run;
      # `default` (or 0) = the server default
ferry show NAME                                                     # incl. Memory limit / CPU limit
ferry update NAME [same flags as create, plus --auto-deploy/--no-auto-deploy]
      # --memory default / --cpu default go back to the server default; limits apply with the
      # next deploy or restart (the command prints which: `ferry restart NAME`, `ferry deploy NAME`, …)
ferry delete NAME [--yes]
ferry deploy NAME [--commit SHA] [--clear-cache] [--follow]        # follow = stream build logs, exit 1 on failure
ferry up [NAME] [--dir .] [--type web] [--environment ENV] [settings flags of create, incl. --memory/--cpu] [-e K=V]...
         [--env-group G]... [--clear-cache] [--follow]
      # tar.gz the directory (respect .gitignore/.ferryignore; skip .git, node_modules, target, .venv),
      # create the service if missing from the environment (type/runtime auto), upload → deploy;
      # NAME defaults to dir name
ferry deploys NAME
ferry cancel DEPLOY_ID
ferry rollback NAME DEPLOY_ID
ferry restart NAME | ferry suspend NAME | ferry resume NAME
ferry scale NAME N
ferry status NAME                                                   # instances + cpu/mem against their limits;
      # a stopped instance shows why (`exited (exit code 1)`; `restarting (OOM killed, exit code 137)` when Docker's
      # OOMKilled flag is set — exit code 137 alone is not reported as OOM), with a note on stderr
      # ("Raise the limit with 'ferry update NAME --memory <SIZE>', then 'ferry restart NAME'.")
ferry logs NAME [-f] [--tail N] | ferry logs --deploy DEPLOY_ID [-f] | ferry logs --job JOB_ID [-f]
ferry env NAME                                                     # list
ferry env set NAME K=V... [--no-restart]  |  ferry env unset NAME K... [--no-restart]
ferry domains NAME | ferry domains add NAME DOMAIN | ferry domains rm NAME DOMAIN    # custom domains of a service
ferry domains                                  # the server's domains (§21): status, default, where services are served,
      # and for one that doesn't reach the server: what the last verification found and the DNS record to create
ferry domains connect DOMAIN                   # prints the DNS records to create
ferry domains verify DOMAIN                    # verifies now; exit 1 while its names don't reach the server
ferry domains default DOMAIN | ferry domains disconnect DOMAIN [--yes]
ferry certificates | ferry certs               # every routed hostname with the state of its certificate
ferry run NAME [--follow] [-- CMD...]                               # one-off job / trigger cron now
ferry jobs NAME
ferry db create NAME [--environment ENV] [--kind postgres|redis] [--version V] [--database D] [--user U] [--memory SIZE] [--cpu CPUS] [--wait]
ferry db ls [--environment ENV] | ferry db show NAME | ferry db rm NAME [--yes]
ferry environments | ferry envs [ls]           # §23: services, datastores and where their services are served
ferry environments create NAME                 # prints the DNS record its services need
ferry environments show NAME | ferry environments rm NAME [--yes]
ferry db update NAME [--memory SIZE|default] [--cpu CPUS|default]  # at least one; applied to the running container, no restart
ferry env-group create NAME [K=V...] | ls | show NAME | set NAME K=V... | unset NAME K... | rm NAME
                | link SERVICE GROUP | unlink SERVICE GROUP
ferry blueprint apply [FILE] [--dry-run]       # FILE defaults to ./ferry.yaml, then ./render.yaml
ferry open NAME                                # print (and try to open) the service URL
```

Log output: `HH:MM:SS [instance] line`; system lines highlighted.

## 13. Web client (`web/`)

A single-page app with its own toolchain in `web/` (see `web/README.md`); the
Rust build never runs Node.

* **Stack:** React 19 + TypeScript (strict), Vite, Tailwind CSS v4, shadcn/ui
  (Radix primitives, customized in `src/components/ui`), lucide icons;
  server state in TanStack Query v5 (`src/lib/api/queries/*`), client state
  in Zustand (`src/stores/auth.ts`, `ui.ts`), routing with react-router v7
  (`createBrowserRouter`, history URLs, code-split pages); Vitest for the pure
  helpers (SSE parser, formatting, `.env` parsing, resource limits) and a few
  components (rendered with `react-dom/server`). Light and dark themes.
* **Views:** setup (`/setup?code=…`, the first run: create the account) ·
  login (email + password) · the approval of a `ferry login`
  (`/cli-login?id=…`, outside the shell) · services
  (list, new) · service detail: Overview, Deploys (+ deploy detail with live
  build logs, rollback, cancel), Logs, Jobs (+ job detail), Variables
  (variables, env group links, "save & restart"; route
  `/services/:name/environment`), Settings (build & deploy,
  resources, custom domains, deploy hook) · environments (+ detail) ·
  datastores (+ detail, connection strings, resources) · env groups
  (+ detail) · blueprints (paste
  YAML → dry run → apply) · **Monitoring** and **Domains** — below — ·
  server (incl. default container limits, the Docker host's size,
  **Server logs** — below —, the connected git accounts) · **Account**
  (the email, changing the password, the API tokens — created with a name
  and an expiry, shown once, revoked — and the sessions). Services,
  environments, datastores, env groups, blueprints, Monitoring, Domains,
  server and Account are in the icon rail (`src/components/shell/nav.ts`);
  the Server page's sections live in `?section=`, and the old `?section=monitoring`,
  `domains` and `account` redirect to `/monitoring`, `/domains` and
  `/account` (`src/pages/server/lib.ts`).
* **Signing in** (§20): on load, `GET /api/v1/auth/status` decides between
  the setup page, the login page and the app (`src/stores/auth.ts`:
  `loading` / `unreachable` / `setup` / `signed-out` / `signed-in`). The
  session is an `HttpOnly` cookie the page never reads; a 401
  `unauthorized` on any request means it ended and returns to `/login`
  (`?next=` brings the user back; a wrong password is 401
  `invalid_credentials` and changes nothing).
* **Git connections in the UI** (§18):
  * *Asking for one.* As long as the server has no connected account, the
    services page (the home page) asks to connect GitHub or GitLab — or to
    finish an authorization that was left half-way. It can be dismissed
    (per browser).
  * *Connecting.* The dialog's button sends the browser, in the same tab,
    to the provider's own pages: GitHub registers the server's app, then
    asks which repositories it may read; GitLab asks to authorize the
    server's application, whose Application ID and Secret the dialog takes
    the first time, next to the redirect URI and scopes to create it with.
    No token is typed; "Use an access token instead" is the dialog's other
    way. Options: a GitHub organization, the address of a self-hosted
    instance.
  * *Coming back.* The provider sends the browser to `/git/callback`, a
    page outside the app shell that hands the query parameters to `POST
    /api/v1/git/callback`, goes on to the provider's next page when there
    is one, and otherwise returns to where the user was (kept in
    `localStorage` for an hour; only ever a path of the app) with a toast —
    or says why the account was not connected.
  * *Picking a repository.* A new service's Git source is either a
    repository picked from a "Connected account" (the default) or a
    "Repository URL". The picker lists the repositories of the connected
    accounts with a search (private / archived badges; one without commits
    can't be picked); picking one fills in its default branch and, unless
    one was typed, the service name. Connecting an account from the form
    keeps the form: its draft waits in `sessionStorage` (never the
    credentials of a URL) and the new account is selected on return.
  * *Branches* are a searchable list read from the repository itself when
    the list opens (`GET /api/v1/git/branches`, the default branch first),
    for a picked repository as for a typed URL, in the new-service form and
    in Settings → Build & deploy; a name can still be typed (a branch that
    isn't pushed yet). The settings also say which account clones the
    repository.
  * *Managing.* Server → Connections → "Git accounts" lists the connections
    (how each was authorized, the services it clones for) with "Finish
    connecting", "Authorize again", "Repositories" (GitHub's page of the
    installation), "Replace token" and "Disconnect".
* **Domains in the UI** (§21): **Domains** in the icon rail
  (`/domains`) lists the server's
  domains with their state (`Active`, `Waiting for DNS`, `Misconfigured`,
  `Local`), the default one, and where services are found under each.
  "Connect a domain" asks for the name, then shows the DNS records to
  create — type, name and address, each with a copy button, the names in
  the parent's zone for a subdomain — and what the last verification
  found; the dialog follows the domain and turns to "connected" on its
  own. Each row verifies now, makes the domain the default or disconnects
  it; its records are open while its DNS needs attention. Below, every
  routed hostname with the state of its certificate (asked every 3 s
  while one is on its way: certificates are not in the change feed), or
  how to turn HTTPS on. `src/lib/domains.ts` mirrors
  `ferry_core::domains::connectable_name`. The server's name in the top
  bar and the URL previewed for a new service use the default domain.
* **Environments in the UI** (§23): **Environments** in the icon rail
  (`src/pages/environments/`) lists them, `production` first, each with its
  URL pattern, what it holds and its DNS records; "New environment" asks
  for the name (`src/pages/environments/lib.ts` mirrors the server's name
  rules), then shows the `*.<environment>` records to create when a domain
  of the server is not local. An environment's page lists its services and
  datastores, with "New service" / "New datastore" preset to it
  (`/services/new?environment=`), and deletes it once empty (a 409 shows the
  server's message; `production` has no delete). The new-service form and
  the new-datastore dialog pick the environment (default `production`), and
  the URL preview uses `<name>.<environment>.<domain>`
  (`types.ts` `hostLabel` mirrors `models::host_label`). Once the server
  has more than `production`, service cards and rows, datastores and the
  service and datastore headers show the environment, and the services
  toolbar filters by it (kept with its other view preferences,
  `ferry.services-view`). The Variables tab only offers
  references to the datastores and services of the service's environment.
  Names are unique in an environment only, so the dashboard names a
  service or datastore by its **qualified name** (`src/lib/api/refs.ts`
  `qualifiedName`: `api`, `api.staging`) or its id: the `:name` of
  `/services/:name/…` and `/datastores/:name` (`/services/api.staging/deploys`;
  production's URLs don't change), the key of its cached views, and the
  `ref` of every endpoint, which `splitRef` turns into the name in the path
  and `?environment=` (`endpoints.ts` `resourcePath`; `buildUrl` keeps that
  query and adds the others). References in a service's variables are
  looked up in its environment (`findInEnvironment`); server-wide lists
  (env groups, git connections, metrics) hold qualified names. The `ferry`
  commands the dashboard suggests add `--environment` outside production
  (`cliName`).
* **Monitoring in the UI** (§22): **Monitoring** in the icon rail
  (`/monitoring`) asks `GET /api/v1/server/metrics` every 5 s
  (`useServerMetrics`; TanStack Query stops asking while the tab is
  hidden and asks again when it is back). Cards for the host — CPU with
  the CPU count, memory, each disk with its read / write speed, network
  received / sent — with a `UsageBar` where there is a total, then a
  table of the running service instances and datastores, in the API's
  order (the busiest first), each linked to its page, with "—" for a
  container Docker did not measure. A value that is `null` says "Not
  available"; no container running is an empty state, `containers:
  null` says Docker did not answer. Under them, **Over time** — loaded
  with Recharts (shadcn's `chart` component) only when the page opens
  (`React.lazy`; Recharts and what only it uses stay out of the `vendor`
  chunk) — asks `GET /api/v1/server/metrics/history` every 10 s
  (`useMetricsHistory`, paused in a hidden tab) for the range of a 1 h /
  6 h / 24 h toggle (1 h first): line charts of the host's CPU (0–100 %),
  memory (up to the machine's), disk read / write and network in / out,
  then the CPU and memory of the 5 busiest containers with one legend,
  colored `--chart-1..5`. `src/lib/metrics-history.ts` turns the answer
  into rows: a row of `null`s where two points are more than 2 steps
  apart (ferryd was stopped), so the lines break there; the tooltip says
  the time, the step it averages and each value with its unit. No point
  yet says "Collecting data… first points in about 10 s"; a value never
  read in the range, "Not available". Between the host and the
  containers, **Requests**: the services' requests per second stacked by
  status class (2xx `--chart-1`, 3xx `--chart-4`, 4xx `--chart-2`, 5xx
  `--chart-3`), their p50 / p95 latency, and a table of
  `request_targets` in the API's order — each service linked to its
  page, then "Dashboard" and "Unrouted" — with requests per second (and
  how many), the error rate (the share of 5xx) and p95. Nothing counted
  in the range says "No requests yet"; only the dashboard or unrouted
  requests, "No request to your services in this range" in the charts.
* **Server logs in the UI** (§22): Server → Server logs
  (`?section=logs`) follows `GET /api/v1/server/logs` with `useLogStream`
  (its `query` and `parse` options; on a reconnect it replays from
  scratch, the server's lines replacing the page's) and the `LogViewer`
  of the service logs: a level column colored by level (error red, warn
  orange, info blue, debug gray), error and warning rows marked in the
  gutter, a copy button at the end of each line (`copyLines`; shown on
  hover or focus, always on touch screens), the search, follow that
  pauses when scrolled up, wrap and timestamps; no Download (out of
  scope). The level select (Error / Warn / Info / Debug, Debug first)
  asks the server again (`level=`); the page keeps 2,000 lines. A
  `skipped` event becomes a "N lines skipped" marker row
  (`src/lib/server-logs.ts`), kept by the search and left out of the line
  count.
* **Resource limits in the UI** (§14): "Memory limit" / "CPU limit" selects
  (`Server default (512 MiB)` from `/api/v1/info`, presets, Custom…) in the
  service's Settings → Resources ("Changes apply on the next deploy or
  restart", then a "Restart now" toast), under Advanced when creating a
  service, in the new-datastore dialog, and in the datastore's Resources
  section (applied right away, no restart). `src/lib/resources.ts` mirrors
  `ferry_core::resources` (parsing, formatting, ranges); a new CPU value
  above the Docker host's CPUs is refused, memory above the host's is only
  flagged. Instance cards show each limit ("no limit" when unlimited) and,
  when Docker's `oom_killed` is set, an "OOM killed" badge linking to the
  settings.
* **Transport: REST + SSE** (no gRPC, no WebSocket). Queries and mutations
  are the JSON REST API of §10 on the same origin (no CORS), authenticated
  by the session cookie. Push uses Server-Sent Events read with `fetch()`
  and a streaming parser, with the same cookie: log streams
  (`event: log` … `event: end`) and the change feed `GET /api/v1/events`,
  whose `change` events become TanStack Query invalidations; it reconnects
  with exponential backoff (1 s → 15 s) and, while the feed is down (or 404
  on an older server), falls back to polling.
* **Storage:** nothing about the session (the cookie is the browser's; the
  `ferry.token` of earlier versions is removed on load). UI
  preferences under `ferry.ui` (theme applied before first paint by
  `public/theme-init.js`, so a strict `script-src 'self'` CSP works). While
  a git account is being authorized: `ferry.git.authorizing` (where to go
  back) in `localStorage`, `ferry.new-service.draft` in `sessionStorage`;
  `ferry.git.prompt-dismissed` once the home page's prompt was dismissed.
* **Embedding:** `npm run build` writes `web/dist`; `ferry-api`'s `build.rs`
  embeds every file of it at compile time (`FERRY_WEB_DIST` overrides the
  directory; without a built client it embeds a placeholder page explaining
  how to build it). `ferryd` serves it at `/` (`ferry_api::web`): hashed
  `/assets/*` with `Cache-Control: public, max-age=31536000, immutable`,
  everything else (`index.html` first) `no-cache` + ETag; any other `GET`
  outside `/api`, `/hooks` and `/healthz` that isn't a file gets
  `index.html` (SPA fallback), a missing `/assets/` file stays a 404.
  `GET /metrics` is a route of its own (§22): the client has no page there.
* **Development:** `FERRY_UI_DIR=<dir>` makes `ferryd` serve a built client
  from disk instead of the embedded one (rebuild the client without
  recompiling the server); or `npm run dev` in `web/` (Vite with HMR) proxies
  `/api`, `/hooks` and `/healthz` to `FERRY_API_URL` (default
  `http://127.0.0.1:7878`), SSE unbuffered.

## 14. Resource limits

Every container Ferry creates — service instances, one-off jobs, cron runs
and datastores; not `docker build` — runs with a memory limit, a CPU limit,
a pids limit and log rotation (unless the operator sets them to 0), so one
misbehaving app can't take the host down (§15).

**Data model.** `Service` and `Datastore` have `memory_limit_mb:
Option<u32>` (MiB) and `cpu_limit: Option<f64>` (CPUs, `0.5` = half a
core); `None` = the server default. Migration `0002_resource_limits.sql`
adds the nullable columns to `services` and `datastores`.
`Store::update_datastore` doesn't write them (it persists the engine-owned
columns, so the engine saving a stale row can never revert a limits
change); `Store::set_datastore_limits(id, memory, cpus)` does.
`ferry_core::resources` holds the accepted ranges (16 MiB to 1 TiB, 0.01 to
512 CPUs), `validate`, `round_cpus` (0.01), and the parsers / formatters
shared by the `ferryd` flags, the CLI and blueprints: `parse_memory_mb`
(`512`, `512M`, `1.5G`, `2GiB`; a plain number is MiB; `M`/`MB`/`MiB` all
mean MiB like in Docker), `format_memory_mb` (`512 MiB`, `1.5 GiB`; GiB
only for quarter-GiB multiples, exact at 2 decimals, so `1152 MiB` stays in
MiB and the text parses back — the web client's `formatMemoryMb` matches),
`parse_cpus` (`0.5`, `2`, `500m`; a non-zero amount that rounds to 0 is
an error), `format_cpus` (`0.5 CPU`, `2 CPUs`).

**Configuration** (`Config` field — `ferryd` flag / env, default):

| field | flag / env | default | meaning |
|---|---|---|---|
| `default_memory_limit_mb` | `--default-memory-limit` `FERRY_DEFAULT_MEMORY_LIMIT` | 512 (`512M`) | memory of each container whose service / datastore sets none; 0 = unlimited |
| `default_cpu_limit` | `--default-cpu-limit` `FERRY_DEFAULT_CPU_LIMIT` | 1.0 | CPU likewise; 0 = unlimited |
| `pids_limit` | `--pids-limit` `FERRY_PIDS_LIMIT` | 1024 | processes + threads per container (fork-bomb guard); 0 = unlimited |
| `log_max_size_mb` | `--log-max-size` `FERRY_LOG_MAX_SIZE` | 10 (`10M`) | `json-file` log driver with `max-size`, only when the daemon's default log driver is `json-file` (or unknown): another driver (journald, syslog, fluentd, `local`...) is the operator's choice and is kept; 0 = set no log config (the daemon's own applies) |
| `log_max_files` | `--log-max-files` `FERRY_LOG_MAX_FILES` | 3 | `max-file`, current file included (at least 1) |
| `min_free_disk_mb` | `--min-free-disk` `FERRY_MIN_FREE_DISK` | 1024 (`1G`) | free-disk check threshold; 0 = no check |

`ferryd` validates the flags as it parses them (a bad value stops startup
with an error naming the flag; a non-zero default must be a valid limit, and
a CPU default that rounds to 0, like `0.004`, is refused rather than meaning
unlimited), warns at startup when a default exceeds the Docker host's CPUs
or memory, and prints them in its banner: a `Limits` line (`512 MiB / 1 CPU
per container (default), 1024 pids, logs rotated at 10 MiB × 3`; `unlimited
memory`, `unlimited CPU`, `no pids limit`, `Docker's log settings` for the
settings that are 0, `Docker's journald log driver (kept)` when the daemon's
default driver isn't `json-file`), a `Free disk check` line (`deploys need 1 GiB free`
or `off`), and the host's CPUs and memory on the `Docker` line.
`--oom-score-adj` is not a `Config` field (§15).

**Effective limits** of a container = `config.limits(memory_limit_mb,
cpu_limit)`: the resource's own values, else the defaults (a default of 0 =
unlimited). The container spec gets `Memory` = `MemorySwap` = the memory
limit (no swap beyond it), `NanoCpus` = CPUs × 1e9 (not on a host without
CPU CFS quotas, see below), `PidsLimit` (unset when 0) and `LogConfig`
(only when `log_max_size_mb` > 0 and the daemon's default log driver is
`json-file`). Limits are per
container, not shared: a service with 3 instances may use 3 × its limit,
plus its running jobs.

**Services.** The limits apply to every instance and to the service's jobs
(one-off and cron runs). They are captured in the deploy's launch spec
(`LaunchSpec.memory_limit_mb` / `cpu_limit`, §5.6) when the deploy starts
its instances, so the reconciler, scale, resume and jobs use the live
deploy's limits. Changing them (API `PATCH`, `ferry update --memory`, the
dashboard) only saves them: they take effect with the next deploy or restart
(`ferry restart` reuses the live image, no rebuild). A blueprint apply is
different: it restarts every live service whose limits changed (§11) —
including, on the first re-apply of an existing `render.yaml` after
upgrading, every service whose `plan:` (ignored before) now maps to limits.
Launch specs stored before limits existed have none: their containers get
the server defaults when they are (re)created. Containers already running
when ferryd is upgraded keep running without limits until they are
replaced.

**Datastores.** Created with their limits; changed in place with
`PATCH /api/v1/datastores/{id}`, whatever the datastore's status (§8, §10);
provisioning that keeps an existing container applies the row's limits to
it when they differ. Redis gets `maxmemory` = 3/4 of its memory limit (§8).
Datastores created before limits existed keep running without them until
their limits are changed (PATCH), they are provisioned again (e.g. retried
after a failure) or their container is recreated: nothing is applied at
boot.

**Host capacity.** The engine reads `docker info` (CPUs, memory, Docker root
dir, OS, CPU CFS quota support, default log driver) on first use and caches it (5 s timeout; a failed read isn't
cached — nothing is capped then — and is retried next time). The cache is
never refreshed: after resizing Docker Desktop's VM, restart ferryd.
* Docker refuses a CPU quota above the host's CPU count ("range of CPUs is
  from 0.01 to N"), so the engine **caps** CPU limits at the host's CPUs and
  says so: `the CPU limit (8 CPUs) is more than the Docker host has: capped
  at 4 CPUs` (deploy log and server log; jobs: job log; datastores: server
  log).
* Docker accepts a memory limit above the host's memory; it just protects
  nothing, so it is only a warning (deploy log; jobs: job log; datastores:
  server log).
* On a host whose kernel has no CPU CFS quotas (`docker info`
  `CpuCfsQuota: false`: some NAS / ARM kernels, rootless Docker without the
  cgroup v2 `cpu` controller delegated) Docker refuses any container or
  update with `NanoCpus` ("NanoCPUs can not be set, as your kernel does not
  support CPU CFS scheduler"), while memory and pids limits only warn. So
  no CPU limit is set there — `docker update` leaves `NanoCpus` out too —
  and it is said: at ferryd startup (server log) and as `the CPU limit
  (1 CPU) is not enforced: the Docker host's kernel has no CPU CFS quota
  support` (deploy log and server log; jobs: job log; datastores: server
  log).
* `/api/v1/info` reports `docker_cpus` / `docker_memory_bytes` (read by
  `ferryd` at startup) so clients can check limits against the host.

**OOM visibility.** Docker's `OOMKilled` flag (inspect only — the list API
never reports it) is the proof of an out-of-memory kill; exit code 137 alone
is a SIGKILL, which may have other causes. Docker can record the kill a
moment after it reports the exit (seen on Linux hosts): an instance or a job
that ended with a SIGKILL and no kill on record is looked at a while longer —
its flag, then its `oom` events for 2 s — before it is reported as a plain
exit. That is all the engine can do: the kill of a container that is gone at
once (a job whose only process was killed) is not always on Docker's record
by then (seen on Linux CI), and the job then fails with `exited with code
137`.
* Deploys: a new instance OOM-killed during its health check fails the
  deploy with `instance ab12cd ran out of memory (limit 512 MiB) — raise the
  service's memory limit` (§5.5), also when Docker already restarted it
  (the container's `oom` events tell).
* Jobs: `the job ran out of memory (limit 64 MiB) — raise the service's
  memory limit` (§7).
* Datastores: provisioning fails at once with `the redis container ran out
  of memory (limit 256 MiB) — raise the datastore's memory limit` (§8).
* Running containers: the OOM watcher (§6) logs a server-log warning for
  every kill.
* Status: `InstanceStatus` carries the container's configured
  `memory_limit_bytes` and `cpu_limit` (`None` = unlimited; not docker
  stats' limit, which reports the host's memory for unlimited containers),
  `oom_killed` and `exit_code` (filled for exited and restarting containers). Docker
  clears `OOMKilled` when a container runs again, so `oom_killed` is only
  seen while an instance is restarting or exited; past kills are in the
  server log.

**Free-disk check.** Before a Git, Archive or Image deploy builds or pulls
(§5.3) and before the container of a new datastore is created or a
datastore's image is pulled (§8; recreating an existing datastore's
container is not checked, so the reconciler can still heal it), the engine
checks the free space (`statvfs`: `f_bavail × f_frsize`, the space available
to unprivileged users; in `spawn_blocking`) of the filesystem of
`config.data_dir`, and of the Docker root dir when it is local (the path
exists on this machine and the daemon isn't Docker Desktop, whose root lives
in its VM). Below `min_free_disk_mb` the deploy fails (`build_failed`) or
the datastore goes `failed` with:

```
not enough free disk space on /srv/ferry: 812 MiB free, Ferry needs at least 1 GiB (free some space,
e.g. remove unused Docker images with `docker image prune`, or change the threshold with
`ferryd --min-free-disk`, 0 = off)
```

Paths that can't be checked are skipped (debug log); restarts and rollbacks
are never checked; on non-Unix systems the check does nothing.

## 15. Operational safety

* The data directory is created `0700` (it holds env values, datastore
  passwords, credentialed repo URLs, the secrets of git connections: access
  and refresh tokens, GitHub App private keys, OAuth client secrets);
  `api_token`, `setup_code`, `ferryd.json` and `instance_id` are `0600`.
* The account's password is stored as an Argon2id hash, sessions and API
  tokens as SHA-256 digests (§20): reading the database gives none of them
  away. The server token (`api_token`) is the one credential kept as it
  is, in the data directory.
* Git credentials (in a repository URL, or a git connection's token, §18)
  reach `git` through its environment only, never a command line, the git
  cache or a log, and only for the host of the remote: a host the remote
  redirects to gets none.
* The secrets of git connections never leave the server through the API
  (`GitConnection` is not serializable), a log or a `Debug` output. An
  answer of a provider is only accepted with the single-use `state` the
  server made up for it (§18).
* `ferryd` holds an exclusive lock on `<data-dir>/ferryd.lock`, and records
  ownership of its Docker name prefix on a marker volume `<prefix>-owner`.
  A server refuses to start on a prefix owned by another data dir (or when an
  empty data dir finds foreign containers) unless `--take-over` is given, so
  it can never reconcile away another server's workloads.
* The dashboard/API is only exposed through the public proxy by default for
  local base domains — and with the default `localhost`, to clients on the
  machine only (§3) —; on public domains it must be enabled explicitly
  (`--dashboard-host`), ideally with HTTPS.
* Each request in flight on an HTTP/2 connection takes a slot of the
  proxy's connection limits (global and per address) until its response is
  sent, like a connection: it may hold an upstream connection of its own.
  None left → 503 `overloaded`. At most 100 streams per connection.
* Generated Dockerfiles mount their dependency caches (Go modules and build
  cache, Cargo registry, git and target, uv) under ids of the service
  (`ferry-<service id>-…`): BuildKit shares cache mounts across every build
  of the daemon, and one service's code must not write what another's build
  reads.
* Verifying a domain (§21) makes the proxy answer one path for any host,
  `/.well-known/ferry-domain-check/<token>`, with the token (alphanumeric,
  64 characters at most) and an id made up when the process starts: it
  tells nothing about the services, and nothing in the answer is chosen by
  the caller beyond that token. A server behind NAT with a non-local
  domain asks a public address echo service which IPv4 address it has —
  the only request Ferry makes to a third party on its own; `--public-ip`
  replaces it.
* Shutdown: first SIGINT/SIGTERM drains (API ≤ 10s, then the engine stops
  jobs and records interrupted deploys, ≤ 25s); a second signal exits at once.
* A server killed with SIGKILL cannot stop its builds' `git` / `docker
  build` processes (on Linux the direct child dies with it, on macOS
  nothing stops them). `ferry-build` records each one while it runs
  (`builds/<deploy id>/children/<pid>`); the next engine start calls
  `Builder::reap_orphans`, which kills the recorded process groups whose
  leader is still the recorded process (a reused pid is left alone), and
  only then deletes the stale scratch directories in `builds/`. In the
  engine's boot, both come before anything that needs Docker.
* Proxy: `X-Forwarded-For` is the peer address only (client-supplied
  forwarding headers are dropped; RFC 7239 `Forwarded` is set). Connection
  timeouts (TLS handshake, header read, idle) and a connection cap derived
  from the open-file limit (raised to the hard limit at startup).
* Env values may contain a literal `${{` written as `$${{`.

### One misbehaving service (with the default flags, §14)

| When a service… | what happens |
|---|---|
| leaks memory | the kernel OOM-kills its container at its memory limit (512 MiB by default; no swap beyond it) instead of picking some host process (ferryd, dockerd, a database). Docker restarts it (`unless-stopped`), the kill goes to the server log, and `ferry status` / the dashboard flag the instance while it restarts |
| spins the CPU | it is throttled at its CPU quota (1 CPU per container by default); the other cores stay free. On a 1-CPU host the default is the whole host: lower `--default-cpu-limit` there |
| forks without end | it stops at 1024 processes + threads per container (`fork` fails inside the container); the host's process table is untouched |
| logs without end | Docker's `json-file` log rotates at 10 MiB × 3 files: at most ~30 MiB per container (a daemon configured with another log driver keeps it, with that driver's own limits) |
| deploys onto a nearly full disk | the deploy (or a new datastore) fails before building or pulling, with a message naming the path; restarts and rollbacks still work |

Still **not** protected:
* **Builds.** `docker build` runs in BuildKit, which has no per-build memory
  or CPU limit: a build can still use all of the host's memory and CPU.
  Only `--build-concurrency` (default 2) bounds builds, and the free-disk
  check runs before a build, not during it.
* **Disks.** Volumes (datastores, service disks), container writable layers,
  images and the build cache have no quotas: a service writing to its disk
  or its container filesystem can fill the host's disk. The free-disk check
  only stops new deploys and new datastores; `--keep-images` bounds Ferry's
  own images, pruning the rest (`docker image prune`, `docker builder
  prune`) is up to the operator.
* **Disk and network I/O.** No I/O or bandwidth limits.
* **The network inside an environment.** Every service and datastore of
  an environment shares its private network (§3): any of its containers
  can reach the others by name, and datastores are protected by their
  passwords only. Across environments names don't resolve and unpublished
  ports are not routed (§23).
* **Published ports across environments.** Since Docker Engine 28 a port
  published on the host stays reachable at the container's address from
  other bridge networks (Docker accepts it before its isolation rule). Ferry
  publishes every datastore (`datastore_bind_ip:host_port`) and the port of
  every listening service (`127.0.0.1:<ephemeral>`, for the proxy and the
  health checks), so a container of `staging` that knows the private
  address of one of `production` (and, for a datastore, its password) can
  still connect to that port. Closing it needs rules in the host's
  firewall (Docker's `DOCKER-USER` chain), which Ferry doesn't write.
* **Overcommit.** Limits are caps, not reservations: nothing checks that the
  sum of all limits (instances × limit, jobs, datastores) fits the host. When
  the host itself runs out of memory, the kernel's global OOM killer picks
  a victim — see ferryd's score below.
* **Unlimited by choice.** A limit of 0 (`--default-memory-limit 0`,
  `--default-cpu-limit 0`, `--pids-limit 0`, `--log-max-size 0`,
  `--min-free-disk 0`) turns that guard off.

**ferryd's OOM score** (Linux): at startup `ferryd` writes
`--oom-score-adj` (default `-500`, range -1000..=1000, `0` = leave
unchanged) to `/proc/self/oom_score_adj`, so that when the host runs out of
memory the kernel kills containers before ferryd. It never raises a lower
value already set (e.g. systemd's `OOMScoreAdjust=-900` stays). Lowering
the score needs root or `CAP_SYS_RESOURCE`: otherwise ferryd logs a warning
suggesting `OOMScoreAdjust=` in its systemd unit (and `--oom-score-adj 0` to
silence it). Processes ferryd starts (git, the docker CLI) don't keep a
lowered value: `ferry-build` resets their `oom_score_adj` to 0 before exec
(raising it needs no privilege), so a runaway `git index-pack` is not
spared at the expense of the containers and databases. Containers never
inherit it (dockerd starts them). On other systems the flag does nothing
(debug log). The README's systemd unit sets `OOMScoreAdjust=` for ferryd
(no `MemoryMin=`: a memory protection only takes effect when every
ancestor cgroup, e.g. `system.slice`, has one too).

## 16. Coding rules

* Rust 2024, stable. No `unwrap()`/`expect()` outside tests except on
  invariants documented in a comment. No `todo!()` left behind.
* Errors: `ferry_core::Error`; add context to messages ("pulling image nginx:
  …"). Log with `tracing` (`info` for lifecycle, `debug` for detail).
* Blocking work (tar, heavy fs) in `spawn_blocking`.
* Keep public signatures from the stubs. Private modules are yours: split
  `lib.rs` into modules freely.
* New dependencies: add them to **your own crate's** `Cargo.toml` with an
  explicit version (not to the workspace root).
* `cargo clippy -p <crate> --all-targets -- -D warnings` must pass; `cargo fmt`.

## 17. Testing

* Unit tests next to the code; integration tests in `crates/<crate>/tests/`.
* Docker-dependent tests are **gated**: they run only when `FERRY_E2E=1` and
  otherwise return early (print "skipped"). They must:
  * use a unique `name_prefix` (e.g. `ferrytest-<crate>-<random>`), unique
    free ports and a temp data dir, so tests from different crates can run
    concurrently against the same Docker daemon;
  * clean up everything they create, even on failure (containers, volumes,
    network, images tagged with their prefix):
    `docker ps -aq --filter label=ferry.instance=<prefix> | xargs docker rm -f`.
* Example apps in `examples/` (node-hello, python-hello, static-site,
  docker-echo, worker, blueprint) are the fixtures. To deploy one "from git",
  copy it to a temp dir and `git init && git add -A && git commit`.
* Small base images only in tests: `python:3.12-alpine`, `node:22-alpine`,
  `nginx:alpine`, `busybox:stable`, `postgres:16-alpine`, `redis:7-alpine`.
* Resource limits (§14) are checked against the real daemon:
  `ferry-docker/tests/docker_e2e.rs` (`limits_on_create`,
  `update_limits_in_place`, `oom_kills_are_reported`: inspect values and the
  kernel's cgroup files — skipped on cgroup v1 hosts —, log rotation, the
  pids limit, `docker update` and real OOM kills) and
  `ferry-engine/tests/e2e.rs`
  (`resource_limits_apply_to_instances_jobs_and_datastores`,
  `out_of_memory_kills_are_reported`). The container of
  `oom_kills_are_reported` and the job of `out_of_memory_kills_are_reported`
  run under a shell that outlives the kill for a second, so that Docker
  records it while the container is still there (§14); when the job's error
  is not the expected one, its test prints Docker's events for the job's
  container.
* Git connections (§18) never call the real providers in tests:
  `ferry-api/tests/git_connections.rs` runs a fake GitHub Enterprise /
  GitLab on a local socket — accounts, paginated repositories, rejected
  and rate-limited tokens; the manifest conversion, installations and
  installation tokens of a GitHub App, checking the signature of every JWT;
  an OAuth token endpoint whose refresh tokens work once; and the
  repositories themselves over git's dumb HTTP protocol, behind those
  tokens. The GitHub App's RSA key is generated with the `openssl` CLI when
  the tests start (no key is kept in the repository; the app tests are
  skipped without `openssl`). `ferry-build` / `ferry-engine` clone and list
  branches from a local HTTP server that demands the token (also through a
  redirect, which must not get it).
* Accounts (§20): `ferry-api/tests/auth.rs` drives the router as a browser
  would (cookies, `Origin` / `Sec-Fetch-Site`) and as a terminal — setup
  with and without the code, sign-in and its limits, what a session may
  change and from where, password changes, sessions, API tokens and the
  whole `ferry login` exchange; `ferry-cli/tests/cli.rs` runs `ferry login`
  against a fake server (approved, denied, expired, an older server). No
  password is written in a test: each one is made up when the test runs.
* Domains (§21) never use the real DNS in tests: the engine's verifier
  runs against a fake network (`ferry-engine/src/domains.rs`, `FakeNet`:
  what the names under a domain resolve to, what answers at each address,
  the server's public addresses) for every outcome of a verification, the
  schedule and the status changes; `ferry-engine/src/tests.rs` follows a
  service that becomes served under a domain once it reaches the server.
  `ferry-proxy` answers verification requests on a real socket,
  `ferry-tls` reports the state of certificates and is woken by a new
  host, `ferry-api/tests/domains.rs` drives the routes with a mock engine
  and fake certificates, `ferry-cli/tests/cli.rs` the commands against a
  fake server. No test resolves a real name or connects to an address
  outside the machine.
* Environments (§23): `ferry-engine/tests/e2e.rs`
  (`environments_are_cut_off_from_each_other`) runs datastores and workers
  in `production` and `staging` on the real daemon and connects from job
  runs: a staging job reaches staging's datastore by name, and neither
  production's datastore and services by name nor an unpublished port of
  production by address; the reverse holds for production; deleting the
  environment removes its network. A published port at its container's
  address is only logged (§15: it depends on the Docker version). The
  migration, the delete rules, the hostnames and the reference error are
  tested without Docker (`ferry-core` store, config and env tests,
  `ferry-engine/src/tests.rs`, `ferry-api/tests/environments.rs`).
  The same names in two environments: `the_same_names_run_in_two_environments`
  (e2e) runs `api` and `db` in both, checks their own containers, volumes,
  images and hostnames, and that a job of each environment reaches its own
  `api` and `db` by name (the redis password tells them apart); without
  Docker, the store (`same_names_in_every_environment`, the v10 migration
  keeping deploys and job runs), `Naming` (no two Docker names alike),
  the engine (routes and resolved references per environment),
  `ferry-api/tests/same_names.rs` (create, `?environment=`, the production
  default, references and deletes, deploy hooks, blueprints), the OpenAPI
  test (every route of one service or datastore documents `environment`)
  and `ferry-cli/tests/cli.rs` (every name-taking command sends it).
* The background commands of `ferryd` (§19) are tested on the real binary
  in `ferryd/tests/background.rs`: without Docker, a start that fails
  before the server listens (its error reaches the terminal, exit code 1)
  and `status` / `stop` / `logs` when nothing runs; gated, the whole cycle
  `start` → `status` → `logs` → `stop` (the dashboard's server log too),
  and `ferryd run` with its output nowhere (as under systemd): no
  `ferryd.log`, and `GET /api/v1/server/logs` serves its lines.

## 18. Git connections

A **git connection** is an account of a git provider — GitHub or GitLab,
their public instances or a self-hosted one — that this server is
authorized to read the repositories of. It does two things: the dashboard
lists the account's repositories, so a repository is picked instead of
typed, and every repository the connection serves is cloned with its
tokens, so private repositories deploy without credentials in their URL.

**Connections belong to the server, not to a service.** A service names no
connection: its `repo_url` decides which one clones it
(`git_connection_for`, below). An account is authorized once, for every
service — also those created later, by the CLI, a blueprint or the API.

**How an account authorizes the server** (`GitAuth`):

| `auth` | provider | what the user does | tokens |
|---|---|---|---|
| `github_app` | GitHub | confirms the registration of a GitHub App for this server, then installs it and chooses the repositories it may read | installation tokens (1 h), minted on demand with a JWT signed by the app's private key; kept in memory only |
| `oauth` | GitLab | authorizes an OAuth application created for this server | an access token (2 h), renewed with its refresh token |
| `token` | both | pastes a personal access token (the way without a browser) | the token as it is |

The first two happen on the provider's own pages: no token is typed, and
the server only gets read access (GitHub: `contents: read` and `metadata:
read` on the chosen repositories; GitLab: `read_api`, `read_repository`).
A GitHub App can be registered from a **manifest**, so no application has
to exist beforehand: it works for any server, whatever its address,
`localhost` included. GitLab has no such registration: its OAuth
application is created once by the user (redirect URI = the dashboard's
`/git/callback`, the two scopes, confidential) and its `client_id` /
`client_secret` are given to the server the first time; the instance's
next authorizations reuse them.

**Data model.** `GitConnection { id (git-…), provider, base_url, auth,
account, account_name, token, refresh_token, scopes, token_expires_at,
client_id, client_secret, app: GithubApp { id, slug, url, private_key,
webhook_secret }, installation: GithubInstallation { id, url,
repository_selection } }`; one row per `(provider, base_url, account)`,
the account compared case-insensitively. Migration
`0003_git_connections.sql` made the table for pasted tokens, with a
`git_connection_id` on services; `0004_git_authorization.sql` adds the
columns of the other kinds and drops that one, so the connections of a
database that ran the first become `token` connections and its services
are cloned with the connection of their repository's host. `base_url` is
the instance's web URL without a trailing slash (`https://github.com`,
`https://gitlab.com`, `https://gitlab.example.com`), validated by
`validate::git_base_url`. A
connection is **pending** until its authorization is finished
(`is_connected`): a GitHub App that is registered and not installed, an
OAuth application no account authorized yet (its `account` is empty).
Pending connections are listed, so the dashboard can finish them, and
never used. The type is not serializable: the API returns
`GitConnectionView` — `status` (`connected` / `pending`), `auth`, the
account, `client_id`, `app_slug` / `app_url`, `manage_url` (GitHub's page
of the installation, where its repositories are chosen),
`repository_selection` (`all` / `selected`), `push_events` (GitHub
delivers the account's pushes to this server: see **Pushes**), the names
of the `services` it clones for, and for a personal token `token_hint`
(its end), `scopes` and `token_expires_at` — and no secret.

**Authorizing in the browser** takes two calls, made by the dashboard:

1. `POST /api/v1/git/authorize` (`ferry_scm::start`) answers with the page
   to send the browser to. Its `redirect_uri` is the dashboard's
   `/git/callback` page (`validate::git_redirect_uri`: an http(s) URL
   without credentials, query string or fragment).
2. The provider sends the browser back to `redirect_uri` with query
   parameters, which that page hands to `POST /api/v1/git/callback`
   (`ferry_scm::callback`). It answers with the next page, or with the
   connection.

Every page the browser is sent to carries a `state` (48 hex characters)
the server made up and remembers in memory with what it expects back — for
an hour, at most 256 at a time — and an answer is only accepted with it,
once. A restart of the server forgets them: the authorization is started
again.

* **GitHub.** `authorize` answers `method: post`: the browser submits the
  form field `manifest` to `<base_url>/settings/apps/new?state=…` (or
  `/organizations/<organization>/settings/apps/new`, since a private app
  only reads the repositories of the account or organization that owns
  it). The manifest describes a private app named `ferry-<host>-<random>`
  with read access to contents and metadata, and
  `redirect_url`, `setup_url` and `callback_urls` all set to
  `redirect_uri` (`setup_on_update`: GitHub also comes back after an
  installation's repositories were changed). On a server GitHub can reach
  it also asks for a webhook (see **Pushes** below). GitHub redirects with
  `?code=`; the callback converts it (`POST
  /app-manifests/{code}/conversions`) into the app's id, slug, client id
  and secret and private key, saves them as the pending connection of the
  app's owner, and answers with `<app url>/installations/new?state=…`.
  GitHub redirects with `?installation_id=`; the callback reads that
  installation as the app (`GET /app/installations/{id}` — an id that
  isn't one of this app's is refused) and the connection is connected,
  under the account the app is installed on. An installation that waits
  for an organization owner's approval (`setup_action=request`) is told
  so; a suspended one is refused. A callback without `state` but with an
  `installation_id` (GitHub's own pages lead there) re-reads that
  installation, on the connection whose app has it.
* **GitLab.** `authorize` answers with `<base_url>/oauth/authorize?
  client_id&redirect_uri&response_type=code&state&scope=read_api+
  read_repository` — 400 `git_application_required` when the server has no
  application for that instance and the request brings none. An
  application given before any account authorized it is kept as a pending
  connection. GitLab redirects with `?code=`, or with
  `?error=access_denied` when the user refuses (400
  `git_authorization_rejected`); the callback exchanges the code (`POST
  <base_url>/oauth/token`, with the same `redirect_uri`), asks whose token
  it is (`GET /api/v4/user`) and saves the tokens on that account's
  connection.
* **`connection_id`** resumes or repeats an authorization: a GitHub App
  connection goes to its installation page, or is connected at once when
  the app turns out to be installed (`status: connected`); an OAuth
  connection is authorized again, with another application when the
  request brings one; a connection made with a token takes a new token
  instead. Connecting an account that is already connected, by any of the
  three ways, replaces what connected it.

**Pushes.** A GitHub App can have a webhook: GitHub then delivers the
events of every repository the app is installed on, so nothing has to be
added to a repository for its services to deploy on push — what Render
or Vercel do. The manifest asks for one when GitHub can reach the server:
`hook_attributes: {url: <origin>/hooks/github, active: true}` and
`default_events: ["push"]` (the app's read access to contents allows that
event). `<origin>` is the first of these that is on the internet
(`github_app::public_origin`): the origin of `redirect_uri` — the address
the dashboard is used at — else the server's dashboard URL
(`--dashboard-host`). Not on the internet: `localhost`, a host name without
a dot or under a private suffix (`.local`, `.internal`, `.lan`, `.test`...),
and loopback, private, link-local, carrier-grade NAT or documentation
addresses. Without such an address the app is registered without a
webhook, as before. GitHub makes up the secret that signs the deliveries
and hands it back with the registration (`webhook_secret`); if it hands
none back, the server gives the webhook one as the app (`PATCH
/app/hook/config`), and if that fails too the account is connected without
push deliveries. An app registered without a webhook never keeps a
secret, so `GithubApp::webhook_secret` says whether GitHub delivers the
pushes: `push_events` of `GitConnectionView` (once the app is installed).
`/hooks/github` (§10) accepts what any of these secrets signs; a removed
connection's secret stops working with it. Events cannot be added to an
app through GitHub's API: an account connected before, or from an address
GitHub can't reach, gets push deliveries by connecting it again from the
server's public address (a new app replaces the connection's; the old one
stays on GitHub until it is deleted there).

**Tokens** (`ferry_scm::access`). A personal token is used as it is. An
OAuth access token is renewed with its refresh token 5 minutes before it
expires — one renewal at a time per connection, because GitLab's refresh
tokens work once — and both are saved (`Store::set_git_tokens`, which
leaves `updated_at` alone: a renewal is not a change). An installation
token is minted when needed (`POST /app/installations/{id}/access_tokens`,
authenticated by a JWT: RS256, `iss` = the app's id, expiring after 9
minutes, signed with `ring`), kept in memory until 5 minutes before its
hour ends, and never stored. When the authorization is gone — the refresh
token revoked, the app uninstalled or deleted — the error says to connect
the account again.

**With a token** (`POST /api/v1/git/connections`): the token is checked by
asking the provider whose it is — GitHub `GET /user` (`api.github.com`, or
`<base_url>/api/v3` on GitHub Enterprise Server), GitLab `GET
<base_url>/api/v4/user` — always as `Authorization: Bearer`. The answer
gives the account, and what is known about the token: its scopes (GitHub's
`x-oauth-scopes`, for classic tokens; GitLab's `GET
/personal_access_tokens/self`) and its expiry
(`github-authentication-token-expiration`; `expires_at`). Needed: on GitHub
a classic token with `repo` (or a fine-grained one with read access to
Contents and Metadata), on GitLab `read_api` + `read_repository`.

**Which connection clones a repository** (`git_connection_for`).
`GitConnection::serves(repo_url)`: an http(s) URL of the same scheme, host
and port as `base_url` (below its path when it has one), read by
`git::parse_http_url`, which refuses anything that isn't a plain URL:
credentials, unusual characters, other schemes. A URL with credentials of
its own, an ssh URL and a local path are never served, so a token is never
sent anywhere but to its own provider. Among the connected connections
that serve the URL, the one of the repository's owner
(`https://github.com/<account>/…`) comes first, then the most recently
updated. A GitHub App is only used for the account it is installed on (its
tokens read nothing else); a user's OAuth or personal token is tried for
any repository of its instance.

**Listing repositories** (`GET …/connections/{id}/repositories`). A GitHub
App: `GET /installation/repositories`, exactly what the account allowed.
Otherwise GitHub `GET /user/repos?sort=pushed` (owned, collaborator and
organization repositories), GitLab `GET
/projects?membership=true&order_by=last_activity_at`. 100 per page, at
most 10 pages (`truncated` says when there are more), the pages after the
first fetched 4 at a time when the provider says how many there are.
Nothing is cached on the server; the dashboard keeps a listing for a
minute and has a Refresh button.

**Branches** (`GET /api/v1/git/branches?repo_url=`) are asked from the
repository itself, not from the provider's API: `git ls-remote --symref
<url> HEAD 'refs/heads/*'` (`ferry_build::remote_branches`, 20 s), with
what a deploy would clone with — the connection that serves the URL, the
credentials the URL carries, or nothing. It therefore works for any URL a
service can deploy from (other hosts, ssh, a path on the server) and shows
what a deploy will see. The answer has the default branch (the remote's
`HEAD`) first, then the others by name, and `connection_id` when a
connection was used. A remote that refuses, isn't found or doesn't answer
is 502 `git_remote_unreachable`, with the hint of the next paragraph.

**Cloning** (§5.3). The pipeline asks `ferry_scm::repo_access` what reads
the deploy's `repo_url`, logs `==> Cloning with the GitHub account
'octocat'` and hands `BuildSource::Git` the credentials: the token as the
password, with the username `x-access-token` (GitHub) or `oauth2`
(GitLab). `ferry-build` gives them to git like credentials embedded in a
URL (§15). A connection that can't produce a token is said (`==> Warning:
the … can't be used (…): cloning without it`) and the clone goes on
without it: a public repository still deploys. When the remote refuses the
clone, the deploy log gets a `==> Hint:` — add the repository to the app's
installation; check the account's access or connect it again; the token
may have expired; or, without a connection, that a private repository
needs its account connected to the server. A deploy's `source` and the git
cache only ever hold the plain URL.

**Provider failures** never answer 401 (which means "wrong Ferry token" to
API clients: the dashboard signs out). An authorization the provider
refuses is 400 while it is being made (a rejected token or code, a user
who said no) and 409 when it is what a connection has stored (also a
pending connection asked for its repositories) — both with code
`git_authorization_rejected` — and an unreachable, failing or
rate-limiting provider is 502 `git_provider_unavailable`. Messages name
the provider and never contain a secret.

**Removing.** `DELETE /api/v1/git/connections/{id}` is refused (409) while
the connection clones the repository of services, unless `force=true`;
those services keep their repository and are cloned without credentials
from then on (or with another connection that serves it). What was
authorized stays on the provider until it is removed there: the GitHub App
(in GitHub's settings), the OAuth grant, the token.

**Change feed.** Connections are the `git_connection` kind of §10's feed,
fingerprinted by `id` and `updated_at` only: a renewed token is not a
change.

Not covered: pushes from GitLab (no webhook is registered there and
`/hooks` has no GitLab endpoint: a GitLab repository deploys on push
through a deploy hook called from its CI), moving an app's webhook when
the server's public address changes (connect the account again), a
repository that both an app and a hand-made webhook deliver for (each
delivery deploys),
encrypting the stored secrets beyond the data directory's permissions
(§15), and connecting accounts from the CLI or a blueprint (both deploy
repositories through the server's connections, like the API).

## 19. Running the server (`ferryd`)

`ferryd` is one binary: the server's options (`ferryd --help`) and five
commands.

| command | does |
|---|---|
| `ferryd [options]` | `start` when stdin and stdout are a terminal (and it is not PID 1, Unix only), `run` otherwise: a service manager, a container, a pipe and a script get the foreground server they supervise |
| `ferryd start [options]` | starts the server in the background and returns once it listens |
| `ferryd run [options]` | the server itself, in the foreground, until SIGINT / SIGTERM (a second one exits at once) |
| `ferryd stop` | SIGTERM to the server of the data directory, then waits (up to 60 s) until it released the lock; a second `stop` is the server's second signal: it exits at once |
| `ferryd status` | where the server of the data directory listens; exit code 0 when one runs, 3 when none does |
| `ferryd logs [-f] [-n N]` | the end (100 lines) of `ferryd.log`, and with `-f` what is appended to it |

Options are written after the command (`ferryd run --data-dir …`); one in
front of a command is an error, not ignored. `stop`, `status` and `logs`
only take `--data-dir` / `FERRY_DATA_DIR`.

**Finding the server** takes two files of the data directory. The lock
`ferryd.lock` (§15) says whether a server is alive: nothing else is trusted
for that. `ferryd.json` (`0600`) says what it is — `ServerState { pid,
version, started_at, background, ready: { api_url, summary }? }` — written
by every server (`run` too) when it has the lock, completed with `ready`
(the lines of the startup banner) when the API listens, and removed when
it stops. A `ferryd.json` without the lock held is a leftover of a server
that was killed and is ignored; a lock held without the file (a server of
an older version) is "running" for `status` and an error for `stop`, which
never signals a process it can't name.

**`start`** (`ferryd::daemon::start`, Unix only — elsewhere it says to use
`ferryd run`):

1. A server already holds the data directory: prints where it listens and
   exits 0, changing nothing.
2. Opens `<data-dir>/ferryd.log` for appending (`0600`), after moving a
   file bigger than 10 MiB to `ferryd.log.1`.
3. Executes itself as `ferryd run --detached <the same options>` — the
   command line as typed, so relative paths and the environment mean the
   same — with stdin from `/dev/null`, stdout and stderr to the log, in a
   session of its own (`setsid`): closing the terminal (SIGHUP) and Ctrl-C
   in it no longer reach the server.
4. Polls, every 50 ms: the child exited → prints what it logged (its
   `Error: …` included) and exits 1; `ferryd.json` has the child's pid and
   `ready` → prints the banner under "running in the background (pid N)",
   the warnings and errors it logged while starting, and how to follow and
   stop it; after 60 s → exits 1, saying the server keeps starting.

The banner ends with what to do next, decided when it is printed (`start`,
`status` and `run` alike): `Create your account: <api_url>/setup?code=…`
while `<data-dir>/setup_code` exists (§20), else `Connect the CLI : ferry
login`. It never prints a token.

The server logs with colors only when its stdout is a terminal (and
`NO_COLOR` is unset): never into `ferryd.log`, a pipe or the journal.
Nothing rotates `ferryd.log` while a server runs; a long-lived server
belongs under a service manager with `ferryd run` (README, "Running the
server"). Either way the server also keeps its last 2,000 lines in memory
for Server → Server logs (§22): the dashboard reads them with `run` and
`start` alike, and `ferryd logs` and the file stay as they were.

## 20. Accounts, sessions and API tokens

A server has **one account**: its administrator (`users`, one row). There
are no teams or roles (§1): whoever is authenticated can do everything.
What differs is how each client proves who it is.

| client | proves it with | lives |
|---|---|---|
| the dashboard | the session cookie (`ferry_session_<port>`), got by signing in with the account's email and password | 30 days after its last use |
| the CLI, scripts, CI | an API token, `Authorization: Bearer fy_…` | until revoked, or its `expires_at` |
| scripts on the server | the server token (`<data-dir>/api_token`, `--api-token`) | until the file is replaced |

**Data model** (migration `0005_accounts.sql`). `User { id (usr-…), email
(lowercase, unique), password_hash, created_at, updated_at }`; `Session {
id (ses-…), user_id, token_hash, user_agent, created_at, last_used_at,
expires_at }`; `ApiToken { id (tok-…), name, token_hash, hint, created_at,
last_used_at, expires_at? }`. `password_hash` is an Argon2id PHC string
(`ferry_core::auth`, the crate's default cost, a salt per hash, computed on
a blocking thread). A session secret (`fys_` + 48 hex) and an API token
(`fy_` + 40 hex, like the server token) are random, so the store keeps
their SHA-256 only (`token_hash`): a fast digest is enough when there is
nothing to guess, and a copy of the database authenticates nobody. `hint`
is the end of a token, to tell tokens apart. None of the three types is
serializable: the API answers with `UserView`, `SessionView` and
`ApiTokenView`.

**First run.** While `users` is empty, creating the account takes the
**setup code**: 24 hex characters in `<data-dir>/setup_code` (`0600`),
written by `ferryd` at startup (`ferry_api::setup::ensure_code`) and
printed in a link by the banner (§19). `POST /api/v1/auth/setup` compares
it in constant time, creates the account only if none exists (one `INSERT
… WHERE NOT EXISTS`: of two setups at once, one wins), deletes the file
and signs the browser in. Without the code a server reachable by others —
`--api-addr 0.0.0.0`, the dashboard host of the proxy — could be claimed by
whoever opens it first. A server upgraded from a version without accounts
is in the same state: its next start prints the link.

**Authenticating a request** (`ferry_api::auth::authenticate`, the
middleware of the `/api` router):

1. A bearer token (or `?access_token=` on GET): the server token, compared
   in constant time, else the API token with that digest, unless expired.
   Anything else is 401 `invalid API token`.
2. Else the cookie: the session with that digest, unless expired (401
   `your session has ended`). For a method that changes something the
   request must also come from the dashboard's own pages
   (`same_origin`): `Sec-Fetch-Site: same-origin` when the browser sends
   it, else an `Origin` whose host is the request's `X-Forwarded-Host` /
   `Host`, else (no browser sent the cookie on its own) allowed. Otherwise
   403 `cross_site_request`. With the cookie's `SameSite=Strict`, this is
   the whole CSRF defence: there is no CSRF token to carry.
3. Else 401 `not signed in`.

The handler gets an `Identity` (`Session { session, user }`, `ApiToken`,
`ServerToken`). The account's routes sit behind a second middleware
(`require_session`): 403 `session_required` for a token, before the body is
even read — a token makes no tokens, changes no password and approves no
terminal. Using a session or a token records `last_used_at` at most every
5 minutes; for a session it also pushes `expires_at` 30 days ahead.

**The cookie**: `ferry_session_7878=<secret>; Path=/; HttpOnly;
SameSite=Strict; Max-Age=34560000`, plus `Secure` when the request says
`X-Forwarded-Proto: https` (the proxy of §3 sets it). Its name ends with
the port of the address the browser used — of `X-Forwarded-Host` behind a
proxy, else of `Host`; plain `ferry_session` when there is none
(`session_cookie_name`) — because browsers keep cookies per host name, not
per port: two servers reached at `127.0.0.1:7878` and `127.0.0.1:7879`
(§4's several servers on one machine, or two SSH tunnels) would otherwise
overwrite each other's session. The long `Max-Age`
only keeps the browser from dropping it first: the server decides when the
session ends. `SameSite=Strict` doesn't get in the way of links that
arrive from elsewhere (the setup link, a provider's redirect to
`/git/callback`, the page of a `ferry login`): the page is static, and its
own requests are same-site.

**Signing in** verifies the password against the stored hash — or against
a throwaway hash when no account has the email, so both refusals take as
long and say the same (`invalid_credentials`). **Failed attempts** (wrong
password, wrong setup code, wrong current password) are counted for the
whole server, in memory: 10 within 5 minutes refuse further attempts with
429 `too_many_attempts` until the oldest is 5 minutes old. It is not per
client address — behind the proxy that would trust a header — so someone
who can reach the API can delay the administrator: one more reason to keep
the API on localhost or behind HTTPS (§15). Changing the password ends
every other session; `ferryd reset-password` (the forgotten password:
asked twice without echo, or one line of standard input) replaces it in
the database directly — whoever can run it can read the data directory —
and ends every session. API tokens are untouched by both. Both replace the
hash and end the sessions in one transaction (`Store::replace_password`),
and a change only over the hash whose password it checked (409 when a
change or reset came first); a sign-in creates its session only while the
hash it checked is still the account's (`Store::create_session_if_password`).
So a sign-in or change that raced a change or reset never outlives it.

**Open streams** (the change feed, log streams) were authenticated when
they opened: each checks every 10 s that its session or API token still
exists and hasn't expired, and ends when it doesn't — signed out, ended,
ended by a password change or reset, revoked (`auth::stream_end`).

**`ferry login` in the browser** (a device-style flow; the requests live
in memory, `auth::Runtime`, at most 100, 10 minutes each):

1. The terminal: `POST /api/v1/auth/cli {name: "ada@laptop"}` → `{id,
   code, secret}`. It prints `<server>/cli-login?id=<id>` and `code`
   (`ABCD-EFGH`, 8 characters without look-alikes), opens the page, and
   polls `POST /api/v1/auth/cli/{id}/token {secret}` every 2 s.
2. The dashboard, signed in (signing in comes back to the page): `GET
   /api/v1/auth/cli/{id}` shows who asks and the code. The person checks
   that it is the code of their own terminal — a link someone else sent
   shows another one — and approves or denies.
3. Approving creates an API token named after the terminal and keeps it
   for the next poll, which hands it over **once**; the page never sees it.
   A token nobody collected before the request expired is revoked.

The terminal then verifies the token and saves it (§12). `--token` /
`FERRY_TOKEN` skip all of this.

**The server token** (`api_token`) stays what it was — it authenticates
every API route but the account's — because existing CLI logins, CI and
scripts on the server use it. It is no longer printed, shown in the
dashboard or accepted by it; it is as exposed as the data directory.

Not covered: several accounts, roles, an audit log, single sign-on,
passkeys or a second factor, sessions shown with their address, limiting
attempts per client, and the scopes of API tokens (each is an
administrator).

## 21. Domains

A **domain** of the server is a name services are served under: every web
service and static site answers at `<service>.<domain>`, for each served
domain, on top of its custom domains. A server starts with one — the
`--base-domain` it is given — and others are connected while it runs,
through the API, the CLI or the dashboard: no restart, no deploy.

| | covers | DNS |
|---|---|---|
| a domain of the server (this section) | every service: `<service>.example.com` | one wildcard record, `*.example.com` |
| a custom domain of a service (§10) | that service: `www.example.com` | one record per name |

**Data model** (migration `0006_domains.sql`). `Domain { id (dom-…), name
(lowercase, unique), source, status, is_default, checks, failures,
created_at, verified_at?, checked_at? }`.

* `source`: `config` — the base domain: one row, kept in step with
  `--base-domain` at every start (`Store::sync_base_domain`: a base
  domain that changed replaces the row, a connected domain of that name
  becomes it) — or `connected`.
* `status`: `pending` (its names don't reach the server yet), `active`,
  or `misconfigured` (they no longer do). A local name — `localhost`,
  `*.localhost`, `.local`, `.internal`, `.test` (`config::is_local_host`)
  — is `active` from the start and never verified: there is no DNS to
  wait for.
* `is_default`: exactly one row (a partial unique index). The default
  domain is the one of a service's URL: `ServiceView.url`,
  `FERRY_EXTERNAL_URL`, the startup banner.
* `checks`: what the last verification found, `[{kind: dns|http, outcome:
  passed|warning|failed|skipped, message}]`. `failures`: how many failed
  in a row (not serialized). `verified_at`: when its names last reached
  the server; `checked_at`: when it was last verified.

**What is served.** `Domain::is_served`: the base domain, and every
domain that is not `pending`. The set lives where every part of the
server already derives hostnames from, the `Config`: `config.domains`
(`ServedDomains`, shared by the clones of a `Config`), replaced from the
store by `ferry_core::domains::reload` at startup and whenever a domain
is connected, verified, made the default or disconnected.
`Config::service_hosts` is `<name>.<each served domain>` (the default
one first) plus the custom domains; `Config::default_host` and
`service_url` use the default domain while it is served, else the base
domain. The proxy routes, the certificates, the URLs of the API and
`FERRY_EXTERNAL_URL` follow without knowing about domains. A server that
sets `--base-domain` loses nothing: that domain is served whatever its
DNS says, as before.

After a change, `Engine::refresh_domains` reloads the set, installs the
routes of every service again under its new hostnames (the upstreams
stay: no instance is touched) and wakes the reconciler. Running
containers keep the `FERRY_EXTERNAL_URL` they were started with until
their next deploy or restart.

**DNS records.** `DomainView.records` is what to create where the DNS of
the domain is managed (`ferry_core::domains::dns_records`):

| type | name | value | |
|---|---|---|---|
| `A` | `*` | the server's public IPv4 address | required: every service |
| `A` | `@` | the same | optional: only to serve the domain itself (a custom domain of a service) |

and the same two as `AAAA` when the server knows an IPv6 address of its
own (optional next to the IPv4 ones). Names are relative to the domain.
Without a known address the records come with `value: null`.

The **public addresses** are `--public-ip` (repeatable; `FERRY_PUBLIC_IP`,
comma-separated) when given. Otherwise the engine finds one IPv4 address
the first time a non-local domain needs it, and remembers it for 30
minutes (2 minutes when it found none): the address of the interface
that routes to the internet when that is a public address; else — a
server behind NAT — what an address echo service sees
(`https://api.ipify.org`, `https://ipv4.icanhazip.com`,
`https://checkip.amazonaws.com`, in that order). An IPv6 address is
never guessed: the one a machine leaves with is often temporary
(RFC 8981), and no DNS record should hold it.

**Verification** (`ferry-engine/src/domains.rs`). A domain is verified
the way a visitor reaches it, with a name nobody used before:

1. **DNS.** The engine resolves `ferry-check-<10 hex>.<domain>` with the
   system resolver. A new name each time: only a wildcard record answers
   for it, and no resolver has an old answer in its cache. The addresses
   are compared with the server's public addresses, per family: an IPv6
   answer is only judged when the server knows its IPv6 address.
2. **HTTP.** It requests `GET /.well-known/ferry-domain-check/<token>` for
   that name from the addresses it resolved to (4 at most, IPv4 first),
   on the public HTTP port. The proxy answers that path on both
   listeners, for any `Host`, before routing and before the redirect to
   HTTPS, with `<token>.<probe id>` — the probe id is made up when the
   process starts (`config.domains.probe_id()`), so a parked page,
   another server and another Ferry server are all told apart.

The names **reach the server** when it got its own answer. A server that
can't reach its own public address (some networks don't route a machine
back to itself) is believed on its DNS alone — the name resolves to its
public address and the request timed out or was refused — with an `http`
warning that says to check the firewall. Every other outcome says what
it found: no record yet; records that point elsewhere, and where;
several records of which some are another machine's; a private address
(reachable from the server, not from the internet); something in between
that forwards (a CDN, a load balancer); another server answering.

| change | when |
|---|---|
| `pending` → `active` | the first verification that reaches the server. Every service is served under the domain at once, and when the default domain was a local name (or one that is not served), this one becomes the default: the URL of a service should be one its visitors can open |
| `active` → `misconfigured` | 3 failed verifications in a row. The domain **stays served**: an outage of the DNS must not take the services down, and nothing else would answer for these names |
| `misconfigured` → `active` | the next verification that reaches the server |

The verifier (one task) looks every 5 s, or when a change wakes it, for
the domains that are due: `pending` ones every 15 s during their first
hour, then every minute for a day, then every 10 minutes like `active`
ones; `misconfigured` ones every minute. `POST
/api/v1/domains/{id}/verify` verifies now. One verification runs at a
time; resolving is bounded by 5 s, connecting by 4 s, a request by 6 s.

**Hostnames are claimed once.** Connecting a domain and adding a custom
domain take the same global lock (§10). A domain is refused when it
would put a service on the dashboard's host or on a custom domain of
another service. A custom domain can't be `<service>.<domain>` under any
domain of the server, pending ones included (`Config::claimed_hosts`),
and a new service can't take a name whose hostnames are custom domains.
At most 20 connected domains (`MAX_DOMAINS`): each one adds a hostname —
and with HTTPS a certificate — to every service.

**Certificates.** With HTTPS on, every routed hostname that is not local
gets its own certificate by HTTP-01, as before; a hostname under a
connected domain only exists once the domain is verified, so its
challenge can be answered. What changed is when:
`RouteTable::hosts_changed()` wakes the certificate loop
(`CertManager::spawn_with_wake`) 2 s after the set of routed hostnames
changed, instead of at its next pass, so the services of a domain that
was just verified have their certificates within seconds. `GET
/api/v1/certificates` reads the state of each routed hostname through
`ferry_core::tls::Certificates` (implemented by the manager): `issued`
with `expires_at`, `issuing`, `pending`, `failed` with `error` and
`retry_at` (the manager's backoff), `local`, or `disabled` without
HTTPS.

**Changes** reach the dashboard through the change feed (kind `domain`,
§10): a verification that changes nothing but `checked_at` is a change
too, which is how the dashboard shows when a domain was last looked at.

Not covered: a wildcard certificate (one per domain instead of one per
hostname; it takes the DNS-01 challenge, so the API of the DNS provider —
and with it, creating the records from the dashboard after authorizing
Ferry on the provider's own page); serving the dashboard under a
connected domain (`--dashboard-host` decides, at startup); turning HTTPS
on without a restart; verifying from outside (the check runs on the
server: it can't see a firewall that only lets the server reach itself);
choosing the domains per service (every service is served under every
domain); internationalized names (use the punycode form).

## 22. Monitoring

The Monitoring page answers "why is it slow?" without SSH: how busy the
machine is right now and over the last 24 hours, which service or
datastore uses it, and how the services answer their requests; Server →
Server logs answers "what is Ferry doing?" — why a deploy failed, why a
certificate was not issued — with ferryd's own log. Nothing to install:
ferryd reads the numbers itself and keeps 24 hours of them in its own
database (Prometheus, Grafana and log shipping are not bundled). For a
Prometheus that already runs elsewhere, `GET /metrics` publishes the same
numbers in its text format (below).

`GET /api/v1/server/metrics` (§10) → `engine.server_metrics()`
(`ferry-engine/src/metrics.rs`), which reads the host and the containers
at the same time:

* **Host** (Linux): CPU from `/proc/stat` — busy time over all the CPUs,
  0–100 % of the whole machine, waiting for I/O counted as idle — and
  the CPU count (its `cpuN` lines); memory from `/proc/meminfo` — used =
  `MemTotal - MemAvailable`, without the page cache, like `free`
  (`MemTotal - MemFree - Buffers - Cached - SReclaimable` before Linux
  3.14); network from `/proc/net/dev`, summed over the interfaces but
  `lo`, `docker*`, `br-*` and `veth*` (the same traffic would count
  twice); disks: the filesystem of the data directory, then Docker's root
  directory when it is a local one on another filesystem (not on Docker
  Desktop), each found by walking up to its mount point, its space from
  `statvfs` (used = blocks − free blocks, like `df`) and its speed from
  `/proc/diskstats` (the line of its `major:minor`, sectors of 512
  bytes; none for btrfs, ZFS or network filesystems). Read in a blocking
  task, bounded by 3 s. No crate: a few small parsers, unit-tested on
  sample `/proc` files.
* **Rates.** CPU % and every bytes-per-second value compare two readings
  of the kernel's counters. The engine keeps the last one
  (`HostSampler`): a call within a minute of it measures since then (at
  least one second); otherwise the call reads, waits a second, and
  reads again — while Docker samples the containers, which takes as
  long. A counter that went back (a removed interface) gives `null` that
  time.
* **Containers**: the running containers of the server (`ferry.instance`),
  of a service or a datastore the store knows (jobs and builds are left
  out), each inspected (its limits, 3 s) while Docker samples it
  (`docker.stats`, 4 s), all in parallel. A container that does not
  answer in time keeps its row with `null` CPU and memory; listing them
  is bounded by 3 s, after which `containers` is `null` and the host's
  values come back alone. CPU keeps the `cpu_percent` convention (100 =
  one core); memory without the page cache; the limits are the
  container's own, `null` when unlimited. Sorted by CPU, the busiest
  first, unmeasured ones last.

**Platforms.** Linux is the target. Where a value can't be read — on
macOS, everything but the CPU count (`available_parallelism`) and the
disks' space — it is `null` in the API and "Not available" on the page,
logged at `debug` only, and nothing waits for a second reading.

**History** (`ferry-engine/src/history.rs`). From `start` to shutdown, a
task of the engine reads the server every 10 s (a `tokio` interval that
skips the ticks it missed) and stores the reading in one transaction
(`Store::insert_metrics`): the host's values — the disks' speeds added
together — and the CPU and memory of every container of the live view
(not inspected: limits are not kept; one Docker did not measure is left
out). It has its own `HostSampler`, so each rate is the average over the
10 s since its previous reading. A reading that fails, or is not done
within 9 s, is skipped with a warning; nothing stops the task but the
shutdown. Before its first reading, then every 5 minutes, it deletes the
readings older than 24 hours (`Store::prune_metrics`). Neither the
interval nor the 24 hours can be changed.

Migration 7 adds two tables to `ferry.db`: `host_samples` (`at` — Unix
seconds, the key — and the host's values) and `container_samples`
(`WITHOUT ROWID`, keyed by `(at, owner_id, instance)`: the service or
datastore id, the instance or `''` for a datastore; with `kind` and
`name`). Values are `NULL` when not read; a deleted service's rows age
out with the others. With 20 containers, 24 hours take about 15 MB, and
pruning keeps the file at that size (SQLite reuses the freed pages).

`GET /api/v1/server/metrics/history?range=` → `engine.metrics_history`:
`Store::metrics_history` averages the readings with `GROUP BY at / step`
(`AVG` skips `NULL`s) over the 360 steps of the range — the first starts
on the step after the one `now - range` falls in — and the engine keeps
the 5 containers whose CPU peaked highest in the range (an app busy for
ten minutes at night shows; an average would hide it), the busiest
first. A step with no reading has no point: the dashboard breaks its
lines where points are more than 2 steps apart.

**Requests** (`ferry-proxy/src/stats.rs`, `ferry-engine/src/requests.rs`).
The proxy counts every request its handler answers, on both listeners,
once, when the response headers are ready to go out: for the service its
host routes to — the 308 to HTTPS and the suspended / no-upstreams pages
too — else as unrouted (a host no route has, a request without a valid
host, the ACME challenges and domain checks the proxy answers itself,
`CONNECT`). The dashboard's host is the `__dashboard` route, reported as
the target `dashboard`. Each request counts in its status class — 2xx,
3xx, 4xx, 5xx (the proxy's own 502 and 503 pages included; a websocket that
opened, `101`, is a 2xx) — and in a latency histogram of fixed buckets
(`ferry_core::requests::LATENCY_BOUNDS_MS`: 1 ms to 30 s, and longer)
measured until the response headers; websockets stay out of it. A request
that ends before its answer (hyper drops the handler when the client goes
away) counts as a `499`, a 4xx, after the time it waited: a service that
hangs shows as slow, not idle. A request hyper rejects before the handler
(a malformed head, a header timeout) is not counted. Nothing is reset, so
the counters only go up (what a Prometheus export needs).

The counters are atomics in memory, per service, kept by the
`RouteTable` (`RouteTable::request_stats`): each route holds its service's
counters, so counting a request takes no lock, no lookup and no disk
access; a new deploy, a suspension or a deleted route keeps them (until
ferryd stops). The engine reads them through the route table it already
shares with the proxy: no signature changed.

From `start` to shutdown, a task of the engine reads the counters on the
wall clock's multiples of 10 s and stores, in one transaction, what each
target got since its previous reading (`Store::insert_requests`), in the
slot of 10 s that just ended (`at` = the start of the slot, so a step of
60 or 240 s holds exactly 6 or 24 slots); a target without a request
has no row. When storing fails, the previous reading is kept and the
next one counts these requests too: nothing is counted twice or lost.
At shutdown, one last reading adds what came since to the nearest slot,
so a stop loses only the requests answered while the proxy drains (at
most the last 10 s in any case). The live view
(`ServerMetrics.requests`) is that last reading, in requests per second.

Migration 8 adds `request_samples` (`WITHOUT ROWID`, keyed by
`(at, target)`: the service id, `dashboard` or `unrouted`; with the
service's `name`, `status_2xx`…`status_5xx` and one column per latency
bucket, `ms_1`…`ms_30000`, `ms_more`). `Store::prune_metrics` deletes its
rows older than 24 hours with the others. With 20 services, the dashboard
and unrouted traffic all busy every 10 s, 24 hours take about 18 MB
(measured with 190,080 rows), 33 MB with the host and container history.

`Store::request_history` adds up each target's rows by step (`GROUP BY
at / step, target`); the engine then adds the services together per step
— a step the host was read in without a request is a point with zeros,
so a quiet time is not a gap — and each target over the range, named as
in its last step. It goes up to the end of the last slot stored
(`requests::State::stored_until`; at start, the start of the current
slot): a step with no slot stored yet has no point, and the step still
filling counts over its stored `seconds`, so the end of the chart is
neither a false zero nor a fraction of the rate. Percentiles come from
the added-up histograms: exact to the bucket, interpolated linearly
inside it (`LatencyHistogram::percentile`). Requests per second: a
step's requests over its stored seconds; a target's over the range, up to
the last slot stored. The targets come back the services first, the
busiest first, then `dashboard` and `unrouted`.

**Server logs** (`ferry_core::server_logs`, `ferryd/src/logging.rs`). The
server's `tracing` subscriber has one filter — `RUST_LOG`, else `info` —
and two layers: the `fmt` layer that prints to standard output as before
(the terminal, `ferryd.log` under `start`, the journal under `run`), and
one that turns each event into a `ServerLogLine` `{ts, level, target,
message, fields}` — the event's fields and those of the spans around it
(an HTTP request's `method` and `path`), as text; `trace` counts as
`debug`; a `log` crate line keeps the `log.target` it came with — and
pushes it into `ServerLogs`, the last 2,000 lines in memory (nothing is
written to disk; a restart starts empty). That layer has a filter of its
own: every line at `info` and above, but `debug` / `trace` only from
Ferry's crates (targets `ferry*`). The libraries' stay in the output: h2
logs each frame it sends at `debug` (hyper each write at `trace`), so the
stream of the page would log its own frames, without end. A line longer
than 8 KiB — its message, then its fields — is cut, a cut value ending
with `…`. `AppState.server_logs` is the handle the router reads
(`ferry-api` needs no new crate). bollard logs each answer of Docker whole
at `debug` — the variables of the services and the datastores' passwords
among them —, so the filter keeps it at `info` when `RUST_LOG` asks for
`debug` or more, unless it names `bollard`.

`GET /api/v1/server/logs` sends the recent lines at the level asked under
the lock that registers a follower, so none is missed or sent twice.
Logging never waits for a reader: each follower has a bounded queue of
1,024 lines filled with `try_send`; a line that does not fit is counted
for that follower, and the next line it gets carries the count, sent
first as `event: skipped`. A closed follower is dropped at the next line.
The stream ends on shutdown like every SSE stream (§9).

**Prometheus** (`ferry-api/src/prometheus.rs`, `metrics::snapshot`).
`GET /metrics` (§10), behind the same `require_auth` as `/api/v1` (an API
token — what a scrape job sends with `authorization: credentials_file` —
or the session; 401 without), publishes the numbers in the Prometheus
text format 0.0.4, written by hand: no crate, a `# HELP` and a `# TYPE`
line per family, label values escaped (`\\`, `\"`, `\n`). It reads
nothing: `engine.metrics_snapshot()` returns what ferryd already has,
in a few milliseconds, and nothing runs while nobody scrapes.

* The host and the containers of the history's last reading
  (`metrics::LastReading`, kept by `history::read` every 10 s): the
  host's counters as `/proc` gives them (the `HostSampler` keeps its
  whole last reading, not only the counters of its rates) and the
  containers of the live view. A part read more than 30 s ago is left
  out, so a stuck reading never shows as a flat line.
* The proxy's counters (`RequestStats::snapshot`), never reset: a
  ferryd restart is a counter reset, which Prometheus handles. Next to
  each target's histogram the proxy adds up the time of its timed
  requests (`RequestStats::latency_sum`, microseconds in an atomic): the
  histogram's `_sum`. The services' names come from the store.

| Family | Type | Labels | Value |
|---|---|---|---|
| `ferry_build_info` | gauge | `version` | 1 |
| `ferry_host_cpu_count` | gauge | | the CPUs |
| `ferry_host_cpu_seconds_total` | counter | `mode` | the `cpu` line of `/proc/stat` (`user` … `steal`) over `USER_HZ` (100) |
| `ferry_host_memory_total_bytes`, `ferry_host_memory_available_bytes` | gauge | | `MemTotal`, and the total minus the used memory |
| `ferry_host_disk_total_bytes`, `ferry_host_disk_used_bytes` | gauge | `mount_point` | the disks of the live view |
| `ferry_host_disk_read_bytes_total`, `ferry_host_disk_written_bytes_total` | counter | `mount_point` | their sectors of `/proc/diskstats` × 512 |
| `ferry_host_network_receive_bytes_total`, `ferry_host_network_transmit_bytes_total` | counter | `device` | each interface the live view adds up, on its own: a sum would go down when an interface goes away (a VPN restarting), which Prometheus reads as a reset and turns into a spike |
| `ferry_container_cpu_percent`, `ferry_container_memory_bytes` | gauge | `kind`, `id`, `name`, `instance_id` | per running service instance (`instance_id`) and datastore |
| `ferry_http_requests_total` | counter | `target`, `name`, `status_class` | every class, `2xx` to `5xx`, zeros included |
| `ferry_http_request_duration_seconds` | histogram | `target`, `name` | `LATENCY_BOUNDS_MS` in seconds, then `+Inf`; WebSockets left out of it |

The host's counters count from the machine's boot (an interface's from
its own start): `rate()` over them gives the live view's rates, and the
Monitoring page's CPU % is
`100 × (1 − rate(idle + iowait) / rate(all modes))`. `target` is the service id,
`dashboard` or `unrouted` (a service may be named either), `name` its
qualified name (`api`, `api.staging`: §23, the same name in two
environments stays two series). The label of an instance is `instance_id`, not `instance`:
Prometheus gives every series it collects an `instance` label (the
target's address) and would rename ours `exported_instance`. Limits are
not published: the 10 s reading does not inspect the containers. A value
ferryd can't read (macOS, Docker not answering, a container it did not
measure) is left out, never 0 or NaN, and so is a family without a
sample. When the store can't give the services' names, their ids stand
for them rather than failing the scrape. From another machine, Prometheus
scrapes `https://<dashboard host>/metrics` through the proxy, where those
requests count as `dashboard`.

Added for it, nothing changed: `Engine::metrics_snapshot` (default: an
error), `dto::{MetricsSnapshot, HostCounters, DiskCounters,
NetworkCounters}` and `requests::TargetRequestTotals` in `ferry-core`,
`RequestStats::latency_sum` in `ferry-proxy`,
`ferry_api::prometheus::{render, CONTENT_TYPE}` and
`openapi::METRICS_PATH`.

## 23. Environments

An **environment** groups services and datastores on a private network of
their own: `production`, which every server has, and the ones created next
to it (`staging`, `qa`…). Its containers reach each other by name; nothing
of another environment does, except through public URLs. One server runs
staging and production side by side.

**Data model** (migrations `0009_environments.sql`,
`0010_names_per_environment.sql`). `Environment { id
(env-…), name (unique, the rules of service names), created_at }`.
`Service.environment` and `Datastore.environment` hold the *name* of their
environment (environments are never renamed): picked when the resource is
created (`CreateService.environment` / `CreateDatastore.environment`, an id
or a name; omitted = `production`) and never changed. The migration adds the
table and the `production` row, and sets every existing service and
datastore to `production` (a column default: SQLite can't add a foreign key
with a non-NULL default, so the store checks the environment exists on
create — NotFound — and refuses to delete one that holds anything).
`production` keeps the network, Docker names and hostnames of a server set
up before environments: an upgrade restarts nothing and changes no URL.

**Names.** A service or datastore name is unique in its environment, not
on the server (`Store::name_taken_in`, a unique index on `(environment,
name)`; migration 10 rebuilt both tables without the old `UNIQUE` on
`name`, with foreign keys off — `Store::migrate` — so deploys, job runs
and links stay): staging runs `api`, `web` and `db` with the same names
and settings as production. Twice in one environment is a Conflict: `name
'api' is already in use in environment 'staging'`. A name is looked up in
one environment: `?environment=` on the API (§10), `--environment` in the
CLI (§12), the qualified name in the dashboard's URLs (§13); without one,
`production` (`Store::find_service` / `find_datastore`, kept for that;
`find_service_in` / `find_datastore_in` take the environment). Docker names
carry the environment outside production (§4). Server-wide lists name
services by qualified name (`api.staging`): env group views, git
connection views, the metrics and their history (§22, the `name` label of
`/metrics`). A service of `production` and another environment never share a name (`checks::check_environment_name_free`
/ `check_service_name_free`, also for blueprints): once
`*.staging.<domain>` exists, `staging.<domain>` exists in DNS without a
record of its own and the domain's `*.<domain>` stops answering for it
(RFC 4592), so the production service `staging` would lose its hostname.
The same holds for the dashboard's host: an environment can't be named
`ferry` while the dashboard is `ferry.<domain>` under a domain of the
server, and a domain that would put one there can't be connected
(`check_domain_free_of_environments`); environment creation takes the
domain lock after the names lock for that. `--dashboard-host` is set at
startup, so the engine only warns, at start, about a dashboard host an
environment hides.

**Networks** (`ferry-engine/src/environments.rs`). Each environment has a
bridge network, `Naming::environment_network` (§3): `production`'s is the
server's network, the others are `{prefix}-env-{name}`. Creating an
environment makes its network (`Engine::create_environment`; when Docker
refuses, the row is removed again: 502); deleting one removes it
(`Engine::delete_environment`, `Docker::remove_network`: one that is
already gone is fine, one with containers still attached is a Conflict).
The engine makes the network of every environment when it starts (one it
can't make is a server-log warning; production's still stops the start), and a
container whose network is missing (removed behind Ferry's back) gets it
made and is started once more (`environments::run_container`). Service
instances, job runs and datastores join their environment's network only;
the proxy and health checks reach containers through their ports published
on `127.0.0.1` (§3), whatever the environment.

**Hostnames.** Outside `production` a web service or static site answers at
`<service>.<environment>.<domain>` under every served domain
(`Service::host_label` = `<name>` or `<name>.<environment>`, used by
`Config::service_hosts`, `service_url`, the health check's `Host`,
`FERRY_EXTERNAL_HOSTNAME` / `FERRY_EXTERNAL_URL`); production keeps
`<service>.<domain>`. Custom domains work as in production. The claims of
hostnames (§21) use the host label: a custom domain can't be
`shop.staging.<domain>` while `shop` is in `staging`. Each environment gets
a wildcard DNS record of its own, `*.<environment>.<domain>`, for every
domain of the server that is not local (a domain's `*.<domain>` doesn't
reliably answer for names two levels down: a resolver stops at any record
under `<environment>.<domain>`) — `EnvironmentView.dns`, which the dashboard
and `ferry environments create` show. Local domains need nothing:
`*.localhost` resolves at any depth.

**References.** A `${{datastore.NAME…}}` / `${{service.NAME…}}` reference
resolves inside the environment of the service that uses it
(`Store::environment_reference_targets`: that environment's datastores and
services only, so `${{datastore.db.connectionString}}` gives each
environment's `web` its own `db`); env groups stay server-wide and
their references follow the service using them. Deleting a service or
datastore is held back only by the references of its own environment
(`checks::referencing_services`). One to a datastore or
service of another environment fails the deploy before anything is built or
pulled (`env::check_environment`): `cannot resolve environment variables:
env var DATABASE_URL: datastore 'db' is not in environment 'staging' (it is
in 'production'): a service only reaches the datastores and services of
its own environment`. Services waiting for a referenced service's first
deploy (§5) only wait for their own environment's.

**Deleting.** Refused for `production`, and while the environment holds
services or datastores — `environment 'staging' still holds service 'shop',
datastore 'shop-db': delete them first` — under the names lock (§10).

**Blueprints** apply to `production` (§11).

**Changes** reach the dashboard through the change feed (kind
`environment`, §10).

Not covered: renaming an environment or moving a service to another one; copying an environment;
promoting a deploy from staging to production; blueprint `environments:`
sections; who may see or change which environment; CPU or memory limits per
environment; the published ports of §15.
