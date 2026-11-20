# Tondi native Testnet discovery

This adaptation replaces the old Kaspa crawler, protocol-version activation checks,
P2P/gRPC stack, cloud defaults and persistent peer database with a small native
Note RPC health crawler and authoritative DNS service. It targets one current
Testnet. The original ISC license is retained; the starting Foundation source
commit is `95ec10826b4609b2f93bb08f961731986c510172`.

```sh
cargo build --release --locked
./target/release/tondi-seeder \
  --manifest ../Tondi/testnet/bootstrap.json \
  --dns-listen 127.0.0.1:19553 \
  --http-listen 127.0.0.1:19210 \
  --zone seed.tondi.test. --allow-private
```

No default public peers or cloud services are embedded. The public manifest pins
`chain=testnet`, `protocol=tondi-native`, genesis/network hashes and `tonditest`
addresses. Bootstrap defaults to its explicit RPC URL. Probes require matching
identities, trusted certified progress and bounded replies. Regressed, stopped,
unreachable or wrong-network peers expire. Candidates are bounded to 64, with
eight concurrent probes. Only numeric RPC URLs are accepted; link-local metadata
endpoints, broadcast, unspecified hosts, URL credentials and redirects are rejected.
Progress history is retained for current candidates even when they disappear from
published answers: a stopped certified prefix cannot become fresh again on the
next poll. The endpoint must advance before it can return to discovery answers.

The service publishes bounded A/AAAA records, HTTP RPC SRV records at
`_tondi-rpc._tcp.<zone>` and TXT identity metadata. UDP and TCP use the same
listener port. Stale peers are removed from answers. It is authoritative for the
configured zone and does not offer recursion. `/v1/peers` exposes the same live
candidate set. HTTPS endpoints use explicit HTTPS peer URLs rather than the HTTP
SRV profile.

DNS and HTTP discovery do not establish membership, checkpoint trust, endpoint
honesty or consensus validity. Nodes verify their own journal/certificates and
require explicit recent trust anchors. A one-validator laptop network remains
one operator's network. `.test` is a local zone; public DNS delegation and new
reachable hosts must be configured when resources exist.

Run `cargo test --locked` and `cargo clippy --all-targets --locked -- -D warnings`.
Rust 1.95 and the committed Cargo.lock pin the build. After `cargo build --locked`,
`python3 tests/progress.py --binary target/debug/tondi-seeder` checks actual HTTP
polling, a stopped prefix remaining unpublished, and recovery after real progress.
It uses local synthetic status replies and about 90 seconds of real wall-clock time.
The parent node launcher `../Tondi/scripts/testnet.py` builds/starts/checks/stops
both processes without a container, CI or a cloud account. See the parent's
`docs/TESTNET.md` for the single-chain startup and replacement procedure.
