# Desktop observer installation contract

## Data flow and boundaries

`kodechain-desktop` is a native Rust/egui application. It does not embed the Go
engine, WebView, Node.js, or a remote Docker control endpoint. It calls the local
Docker Engine through Docker Compose and runs the Go node in its own container.
The `kdc-control` crate is the shared implementation used by the GUI and CLI.

The user chooses a network (`mainnet`, `testnet`, `localnet`) and consensus
(`DPOS`, `PBFT`). The node role is always `observer` in this installer. Validator
membership, signing keys, and stake remain a separate operator workflow.
Mainnet and testnet identity, genesis, seed list and image digest come from the
signed manifest. Localnet asks the operator for its network ID, chain ID,
genesis SHA-256, pinned enode seeds and image digest; these values are checked
before the container is started and the original genesis files are not edited.
The default persistent data path is separated by network and consensus; an
operator override remains explicit and is reused only for that install.

## Signed manifest schema

The HTTP document is `SignedSeedManifest`: base64-encoded JSON payload plus
base64 Ed25519 signature over the exact payload bytes. The payload is a
`SeedManifest`:

```json
{
  "schema_version": 1,
  "version": 1,
  "issued_at_unix": 1790000000,
  "expires_at_unix": 1790600000,
  "networks": {
    "testnet": {
      "dpos": {
        "network_id": "KDC_NETWORK_1",
        "chain_id": "KDC_CHAIN_1",
        "genesis_hash": "<canonical DPoS genesis hash>",
        "seeds": [{"peer_id":"<PeerID>","enode":"enode://<PeerID>@seed.example:30404"}],
        "resources": {
          "minimum_memory_bytes": 4294967296,
          "recommended_memory_bytes": 6442450944,
          "minimum_free_disk_bytes": 21474836480
        }
      },
      "pbft": {
        "network_id": "KDC_NETWORK_1",
        "chain_id": "KDC_CHAIN_2",
        "genesis_hash": "<canonical PBFT genesis hash>",
        "seeds": [{"peer_id":"<PeerID>","enode":"enode://<PeerID>@seed.example:30505"}],
        "resources": {
          "minimum_memory_bytes": 4294967296,
          "recommended_memory_bytes": 6442450944,
          "minimum_free_disk_bytes": 21474836480
        }
      }
    }
  },
  "images": {
    "linux/amd64": "ghcr.io/tripkode/kodechain-engine:vX@sha256:<64 hex>",
    "linux/arm64": "ghcr.io/tripkode/kodechain-engine:vX@sha256:<64 hex>"
  }
}
```

Each profile needs at least one TCP P2P seed pinned by the exact `PeerID`. The
operator key is an Ed25519 32-byte private seed stored offline; the public key is
embedded in desktop release builds through `KDC_SEED_TRUST_KEY_HEX`. Production
release CI intentionally fails if that secret is absent. Rotate the root only
through a separately reviewed application release.

On Linux, protect the signing key file with mode `0600`:

```sh
chmod 600 /secure/kodechain-seed-root.hex
kdc-seed-manifest sign manifest.json /secure/kodechain-seed-root.hex signed-manifest.json
kdc-seed-manifest verify signed-manifest.json <public-key-hex>
```

Do not put private signing keys, Access service tokens, faucet keys, or validator
seeds in the manifest. It contains public node descriptors, resource floors,
genesis identifiers, and image digests.

## Runtime and readiness

The generated Compose file:

- binds the REST/API mapping on host loopback only;
- publishes no inbound P2P or UDP port by default; outbound authenticated TCP
  connections to pinned seeds remain available;
- uses a digest-pinned OCI image, persistent host data directory, non-root user,
  dropped Linux capabilities, `no-new-privileges`, CPU and memory caps;
- sets `KODECHAIN_P2P_ROLE=observer` and
  `KODECHAIN_SYNC_TRANSPORT=p2p-only`.

The client distinguishes Docker preflight, image verification, container
startup, process health, P2P authentication, catch-up, and synchronized state.
It reports `synced` only when `/api/node/identity` matches the signed network
profile, at least one authenticated peer exists, `/api/sync/status` says complete,
and a non-empty last-block hash and state root are present. Missing engine fields
cause a visible failure instead of a false ready state.

The GUI also has a read-only monitor path for an existing observer. Set
`KDC_OBSERVER_API` before starting `kodechain-desktop` to populate the API field
and begin monitoring. This path does not pull an image, write a Compose project,
or restart/remove the observed container. Plain HTTP is limited to loopback;
remote monitor endpoints must use HTTPS.

Read-only local API contract:

- `GET /api/node/health`
- `GET /api/node/identity`
- `GET /api/p2p/authenticated-peers`
- `GET /api/sync/status` with `X-Consensus-Type: DPOS|PBFT`

## Lifecycle and release

Stop and container removal preserve the host data directory. Reinstalling with a
new signed image digest recreates the container but reuses that directory. Back
up data before upgrades. There is no automatic data deletion. Never expose the
Docker socket or API to a remote network.

`Dockerfile.observer` builds OCI images for `linux/amd64` and `linux/arm64`. The
OCI workflow publishes a multi-platform digest, SBOM and build provenance, then
signs the digest with keyless Sigstore. The signed seed manifest binds the image
digest to the release trust root. The desktop workflow builds Linux and Windows
packages; OS code signing remains a release-operator credential step, not a
value checked into Git.

Before declaring public readiness, the network operator must publish a real
signed manifest with canonical genesis hashes, reachable seeds, and resource
limits measured against full-history nodes. The six-container local fixture and
Cloudflare lab are not a substitute for that seed service.
