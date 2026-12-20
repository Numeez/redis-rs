# redis-rs
 
A Redis-like in-memory key-value server written from scratch in Rust, with **no dependencies**: no async runtime and no networking crates. The main data structures (the hash table, the AVL tree and the heap) are implemented by hand.
 
The core follows the book [*Build Your Own Redis with C/C++*](https://build-your-own.org/redis/) by James Smith, translated to Rust. The book's design maps to Rust's ownership model in some interesting ways, described in [Design notes](#design-notes). On top of that core, this implementation adds crash-safe snapshot persistence, graceful shutdown, configuration through environment variables, and a measured performance profile.
 
## Features
 
- **Event loop:** a single-threaded server built directly on the `poll(2)` system call, with non-blocking sockets that serve many clients at once
- **Custom hash table:** chaining, power-of-two capacity, FNV-1a hashing, and **incremental rehashing** so resizing never pauses the server
- **Sorted sets:** an **AVL tree** with subtree counts for O(log n) rank and offset queries, paired with a hash map for O(1) score lookups
- **Key expiry (TTL):** a generic **min-heap** of deadlines with lazy deletion, wired into `poll`'s timeout
- **Idle connection timeouts:** connections silent for 5 seconds are closed
- **Thread pool:** large sorted sets are freed on a background worker so the event loop never stalls
- **A binary protocol** with length-prefixed requests and typed responses (nil, error, string, integer, double, array)
 
Added to the book-based core:
 
- **Snapshot persistence:** a versioned, checksummed binary format; crash-safe writes (temp file, `fsync`, atomic rename); TTLs survive restarts
- **Graceful shutdown:** `SIGTERM` and `SIGINT` are handled through a self-pipe in the `poll` loop, so the server saves its data and exits immediately instead of waiting to be killed
- **Configuration through environment variables**, ready for containers
- **A small Docker image** (about 98 MB) that runs as a non-root user
- **`ping` and `save` commands**
 
## Quick start
 
Requires a recent stable Rust toolchain (1.88+, edition 2024). Runs on macOS and Linux.
 
```bash
cargo build --release
 
# terminal 1: start the server (listens on 127.0.0.1:6969)
./target/release/redis-rs
 
# terminal 2: send commands with the bundled client
./target/release/client set name numeez
./target/release/client get name
```
 
Stop the server with Ctrl+C: it saves a snapshot to `./dump.rrdb` and loads it again on the next start.
 
## Running with Docker

```bash
docker build -t redis-rs .
docker run -d --name redis-rs -p 6969:6969 -v redis-data:/data redis-rs
```

The image is a multi-stage build (about 98 MB), runs as a non-root user, and stores its snapshot in `/data`. Mount a volume there so data survives the container being removed. `docker stop` triggers a graceful shutdown that saves the snapshot.

If you change `REDIS_RS_DATA_DIR`, keep it under `/data` (for example `/data/snapshots`): it's the only directory the server's user can write to.

## Running on Kubernetes (kind)

Manifests are in `deploy/k8s/`:

| File | Purpose |
|---|---|
| `statefulset.yaml` | One pod, `redis-rs-0`, with its own volume from `volumeClaimTemplates` |
| `headless-service.yaml` | `redis-rs-headless` (`clusterIP: None`), a stable DNS name per pod |
| `service.yaml` | `redis-rs`, used by clients and Prometheus |
| `servicemonitor.yaml` | Tells the Prometheus Operator to scrape `/metrics` |

```bash
kind create cluster --name redis-rs
docker build -t redis-rs:slim .
kind load docker-image redis-rs:slim --name redis-rs
kubectl apply -f deploy/k8s/
kubectl get pods,pvc,svc
```

Connect from your machine:

```bash
kubectl port-forward svc/redis-rs 6969:6969 9001:9001
curl localhost:9001/metrics
```

### Why a StatefulSet and not a Deployment

- **No overlap on restart.** A Deployment's rolling update starts the new pod before the old one stops,
  so for a few seconds two servers could write the same `dump.rrdb`. A StatefulSet stops the old pod first.
- **Stable identity.** The pod is always `redis-rs-0`, reachable at
  `redis-rs-0.redis-rs-headless.default.svc.cluster.local`, which is the address replication would use.
- **Storage per pod.** `volumeClaimTemplates` creates `redis-volume-redis-rs-0`, and the same pod
  always gets the same volume back. Scaling up would give each replica its own disk.

### What the setup covers

- **Persistence**: `/data` is a persistent volume. On pod deletion, SIGTERM triggers a final save
  and the replacement pod loads it.
- **Health checks**: readiness and liveness probes on `GET /healthz` (metrics port).
- **Resources**: requests of 100m CPU and 64Mi memory, and a 256Mi memory limit.
  There's no CPU limit, so the single-threaded event loop isn't throttled.

### Monitoring

Prometheus and Grafana come from the
[kube-prometheus-stack](https://github.com/prometheus-community/helm-charts/tree/main/charts/kube-prometheus-stack) chart:

```bash
helm repo add prometheus-community https://prometheus-community.github.io/helm-charts
helm install monitoring prometheus-community/kube-prometheus-stack -n monitoring --create-namespace
kubectl apply -f deploy/k8s/servicemonitor.yaml
```

A Grafana dashboard (ops/sec, commands by type, clients, keys, errors, memory, CPU) is in
`deploy/grafana/redis-rs-dashboard.json`. Import it with **Dashboards → New → Import**.

### Benchmark inside the cluster

`deploy/bench/rrbench-job.yaml` runs [rrbench](https://github.com/Numeez/rrclient/tree/main/cmd/rrbench)
as a Kubernetes Job against `redis-rs:6969`:

```bash
kubectl apply -f deploy/bench/rrbench-job.yaml
kubectl logs job/redis-rs-bench
```

Don't load-test through `kubectl port-forward`: the same benchmark measured
17,654 ops/s through the tunnel and 230,672 ops/s inside the cluster.

## Configuration
 
| Variable | Default | Meaning |
|---|---|---|
| `REDIS_RS_BIND` | `127.0.0.1:6969` | Address and port to listen on. Use `0.0.0.0:6969` to accept connections from other machines or containers. |
| `REDIS_RS_DATA_DIR` | `.` | Directory for the snapshot file `dump.rrdb`. Created at startup if it doesn't exist. |
| `REDIS_RS_METRICS_BIND` | `127.0.0.1:9001` | Address for the HTTP endpoints `GET /metrics` (Prometheus format) and `GET /healthz`. |
 
```bash
REDIS_RS_BIND=0.0.0.0:7000 REDIS_RS_DATA_DIR=/var/lib/redis-rs ./target/release/redis-rs
```
 
The bundled `client` always connects to `127.0.0.1:6969`.
 
## Commands
 
| Command | Description | Reply |
|---|---|---|
| `set key value` | Set a string value (clears any TTL) | nil |
| `get key` | Get a string value | string, or nil |
| `del key` | Delete a key of any type | `1` if deleted, `0` if not found |
| `keys` | List all keys | array of strings |
| `zadd key score name` | Add a member to a sorted set, or update its score | `1` if added, `0` if updated |
| `zrem key name` | Remove a member from a sorted set | `1` if removed, `0` if not found |
| `zscore key name` | Get a member's score | double, or nil |
| `zquery key score name offset limit` | Range query: start at the first member ≥ `(score, name)`, skip `offset`, return up to `limit` | array of `name, score` pairs |
| `pexpire key ms` | Set a time-to-live in milliseconds | `1` if set, `0` if the key doesn't exist |
| `pttl key` | Milliseconds left | number, `-1` if no TTL, `-2` if no key |
| `ping` | Check the server is alive | `PONG` |
| `save` | Write a snapshot to disk now (blocks the server while writing) | nil, or an error |
 
Sorted sets are ordered by score, then by name. Using the wrong type for a key (for example `get` on a sorted set) returns an error.
 
### Example session
 
```text
$ client zadd board 10 alice
(integer) 1
$ client zadd board 20 bob
(integer) 1
$ client zquery board 0 "" 0 10
1) alice
2) (double) 10
3) bob
4) (double) 20
$ client pexpire board 5000
(integer) 1
$ client pttl board
(integer) 4998
$ client get board
(error 1) expect string
```
 
## Persistence
 
The whole dataset is written to a single snapshot file, `dump.rrdb`, in the data directory.
 
- **When it saves:** on the `save` command, and on graceful shutdown (`SIGTERM` or `SIGINT`).
- **When it loads:** at startup, before the server starts accepting connections, so no client ever sees a half-loaded store. A missing file means the server starts empty.
- **Corrupt files are rejected:** if the checksum, magic number, version or structure is wrong, the server refuses to start instead of silently starting with missing data (and later overwriting the damaged file).
- **TTLs survive restarts:** deadlines are stored as absolute Unix times. Keys that expired while the server was down are skipped when loading.
 
### Crash safety
 
A save never damages the previous snapshot:
 
1. the snapshot is written to `dump.rrdb.tmp`
2. `fsync` forces it onto the disk
3. `rename` atomically replaces `dump.rrdb`
 
If the process dies partway through, the old `dump.rrdb` is still complete.
 
### File format
 
All integers are little-endian.
 
| Part | Layout |
|---|---|
| Header | `"RRDB"` (4 bytes), version `u32` = 1 |
| Each entry | marker `u8` = `0x00`, key length `u32`, key bytes, `expire_at` `i64` (Unix ms, or `-1` for no TTL), value type `u8`, value |
| String value | type `0`, length `u32`, bytes |
| Sorted-set value | type `1`, member count `u32`, then for each member: name length `u32`, name bytes, score `f64` |
| Footer | `0xFF`, then an FNV-1a checksum `u64` of every byte before it |
 
The one-byte marker before each entry keeps the end marker unambiguous: without it, a key whose length begins with the byte `0xFF` (for example 255 bytes, encoded `ff 00 00 00`) would be mistaken for the end of the file.
 
## Graceful shutdown
 
On `SIGTERM` or `SIGINT` the server stops accepting work, saves a snapshot and exits with status 0. This matters in containers: the server runs as PID 1, and Linux ignores `SIGTERM` for PID 1 unless a handler is installed, so without one every `docker stop` or Kubernetes pod deletion would wait for its timeout and then kill the process.
 
The handler only sets a flag and writes one byte to a self-pipe (a `UnixStream` pair) whose read end is in the `poll` set. A flag alone has a race: a signal arriving just after the loop checks the flag, but before it calls `poll`, would go unnoticed until the next timeout, which can be indefinite on an idle server. The byte in the pipe makes `poll` return immediately whenever the signal arrives. The race was reproduced with an injected delay before `poll` and confirmed fixed.
 
## Performance
 
Measured with [rrbench](https://github.com/Numeez/rrclient/tree/main/cmd/rrbench) on a MacBook Air, release build, client and server on the same machine, one request in flight per connection:
 
| Test | ops/sec | p50 | p99.9 |
|---|---|---|---|
| `ping`, 1 connection | 46,050 | 21.5 µs | 55.8 µs |
| `ping`, 100 connections | 180,438 | 522 µs | 1.43 ms |
| `get`, 100 connections, 1,000 keys | 179,906 | 517 µs | 1.37 ms |
| `get`, 100 connections, 1,000,000 keys | 157,275 | 587 µs | 1.64 ms |

Inside a kind cluster (Linux, rrbench as a pod, `set`, 50 connections):
**230,672 ops/s, p50 172 µs, p99 908 µs, p99.9 2.95 ms**, with 0 errors over 27.7 million requests.
 
- Tail latency stays within about 3× of the median under every load: no stalls.
- Profiling showed the server is system-call-bound: about 32% of samples in `poll` and 31% in `write`. The data structures barely show up for small keyspaces.
- At a million keys, throughput drops about 13%, consistent with cache misses from pointer chasing in the chained hash table.
 
See the rrbench README for methodology and caveats.
 
## Protocol
 
All integers are little-endian.
 
**Request:** `u32 total_length`, then `u32 nstr`, then `nstr` strings, each encoded as `u32 length` followed by the bytes.
 
**Response:** `u32 total_length`, then one tagged value:
 
| Tag | Type | Payload |
|---|---|---|
| 0 | nil | none |
| 1 | error | `u32 code`, `u32 length`, message bytes |
| 2 | string | `u32 length`, bytes |
| 3 | integer | `i64` |
| 4 | double | `f64` |
| 5 | array | `u32 count`, followed by `count` tagged values |
 
## Project structure
 
```text
src/
├── main.rs        event loop, connection handling, timers
├── poll.rs        FFI binding to poll(2)
├── buffer.rs      input/output buffers and response framing
├── protocol.rs    response serialization
├── operation.rs   command parsing and execution
├── hash.rs        hash table with incremental rehashing
├── avl.rs         AVL tree with rank/select/range queries
├── key.rs         sorted-set key (score, name) and TTL heap entry
├── zset.rs        sorted set: hash map + AVL tree kept in sync
├── min_heap.rs    generic binary min-heap
├── threadpool.rs  worker pool for freeing large values
├── signal.rs      SIGTERM/SIGINT handling with a self-pipe
├── snapshot.rs    snapshot file format, save and load
└── bin/client.rs  command-line client
```
 
## Design notes
 
Some parts of the book's C design don't map directly onto safe Rust. These are the choices made here:
 
- **No intrusive data structures.** The C version embeds tree and list nodes inside its data and uses parent pointers. Here, the tree and hash chains own their nodes through `Option<Box<Node>>`, and all operations are recursive functions that take a subtree and return the new one.
- **Rank and select, not parent-pointer walks.** Without parent pointers, range queries use each node's subtree `count`: `rank(key)` finds a position and `select(n)` finds the key at a position, both in O(log n).
- **Lazy deletion for timers.** Updating or removing a TTL never touches the heap. A new deadline pushes a new entry, and stale entries are discarded when they reach the top by comparing them with the key's current deadline. The idle-connection queue works the same way, using each client's last-active time.
- **One timeout for `poll`.** Before each `poll`, the loop computes the soonest deadline across idle connections and TTLs, capped at one hour, so timers fire on time even when no client is active.
- **Freeing off the event loop.** When `del`, `set` or expiry removes a sorted set with 1000 or more members, the value is moved into a closure and dropped on a worker thread. Rust's `Send` bound guarantees at compile time that this is safe.
- **Snapshotting through borrows.** Saving walks both hash tables (old and new, since a resize may be in progress) through shared references. The borrow checker guarantees that nothing can modify the store while a snapshot is being written.
- **Signals become poll events.** The signal handler only does async-signal-safe work (an atomic store and a `write`). Everything else happens in the main loop.
 
## Testing
 
```bash
cargo test
```
 
The unit tests cover:
 
- the AVL tree (insert and delete at every position, random operations checked against `BTreeSet`), rank, select and range queries, sorted-set ordering, and the min-heap
- snapshots: round trips of strings (including empty, binary and 255- and 511-byte keys) and sorted sets, TTL restoration, skipping of expired keys, 20,000 keys across hash-table resizes, overwriting an existing snapshot, the exact bytes of a one-key file, and rejection of 11 kinds of corrupt file
 
`test.sh` is an end-to-end test of key expiry against a running server. Start the server, then run `bash test.sh`, and the results are written to `ttl_results.txt`.
 
## Limitations
 
This is a learning project, not a Redis replacement:
 
- it uses the book's own binary protocol, not RESP, so `redis-cli` and standard Redis clients can't connect
- only strings and sorted sets are supported, with a small command set
- expired keys are removed by the timer loop only; there is no check when a key is accessed
- snapshots happen only on `save` and on graceful shutdown: a crash or `kill -9` loses changes since the last save
- `save` blocks the server while it writes; there is no background save
- loading reads the whole snapshot into memory before rebuilding the store, so startup briefly needs about twice the data size
- `poll` rescans every connection on each loop iteration, so the cost grows with the number of connections
 
## Acknowledgements
 
Based on [*Build Your Own Redis with C/C++*](https://build-your-own.org/redis/) by James Smith.
