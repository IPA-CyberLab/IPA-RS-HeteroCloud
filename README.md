# HeteroCloud

HeteroCloud is the public control plane for services running on a
HeteroNetwork Kubernetes cluster. It owns customer identity, organizations,
projects, IAM, quotas, service lifecycle metadata, and audit records. Service
data planes such as Flow and Flash remain independent repositories and are connected
through a versioned provider contract.

HeteroCloud does not own VPN membership, node reachability, public-IP
selection, packet forwarding, LiveKit, TURN, or matchmaking.

## Current vertical slice

- Invite/bootstrap-only local accounts with Argon2id password hashes.
- Optional Keycloak OIDC login using Authorization Code with PKCE. Keycloak may
  provide self-registration without exposing a HeteroCloud anonymous register
  endpoint.
- Server-side sessions using an opaque 256-bit cookie and database-backed
  revocation.
- Origin and CSRF validation on every cookie-authenticated mutation.
- Organizations, projects, user and service-account principals, IAM policies,
  policy bindings, Flow and Flash service instances, an outbox, and audit events.
- Default-deny IAM with explicit-deny precedence and an organization boundary.
- A Lean 4 authorization kernel proving the final decision invariants.
- IAM-authorized, five-minute-or-shorter Flow data-plane access contexts.
- A React and TypeScript operations console served by the Rust API.
- A static public website with service introductions, technical explanations,
  and draft policy documents. [Content and design handoff](docs/public-website.md).

There is deliberately no anonymous self-registration endpoint. Public
registration will remain invite-gated until phone/payment verification and
global abuse controls exist.

## Repository boundaries

```text
HeteroCloud
  identity, sessions, IAM, projects, audit, service metadata
      |
      | signed provider/v1 commands
      v
HeteroCloud Flow
  rooms, matching, P2P signaling, LiveKit, STUN/TURN, usage
HeteroCloud Flash
  gVisor-isolated containers, TCP/UDP Services, workload lifecycle
      |
      | Kubernetes Services
      v
HeteroNetwork
  VPN, reachability, direct/forwarded LoadBalancer data paths
```

See [Architecture](docs/ARCHITECTURE.md), [Security](docs/SECURITY.md), and
the [provider contract](contracts/provider/v1/README.md). Flow clients use the
separate [data-plane access contract](contracts/flow-access/v1/README.md).

## Audit event history

Open **監査ログ** in the console to filter organization audit events by time
range, action, decision, principal ID, and resource and to page through older results.

The same history is available from
`GET /api/v1/organizations/{organization_id}/audit-events` with
`audit:ListEvents`. All query parameters are optional and combine with AND.

| Parameter | Behavior |
| --- | --- |
| `start_time` | Inclusive RFC 3339 timestamp |
| `end_time` | Exclusive RFC 3339 timestamp |
| `action` | Exact action name, for example `flash:UpdateInstance` |
| `decision` | `allow`, `deny`, or `error` |
| `principal_id` | Exact actor principal UUID |
| `resource` | Exact resource value from an audit event |
| `limit` | Page size, default 100, bounded to 1–1000 |
| `cursor` | The previous response's `next_cursor`, sent with the same filters |

Results are newest first. The response contains `items` and `next_cursor`,
which is null on the final page. URL-encode query values when calling the API.

With the CLI, sign in with `heterocloud auth login` or use an API key with
`audit:ListEvents` to read one page at a time:

```sh
heterocloud audit list --start-time 2026-12-01T00:00:00Z \
  --action flash:UpdateInstance --decision deny --limit 50 \
  --principal-id 0198a118-073f-79e4-9ca4-0c1c2501c031
```

The default JSON output includes the full events and `next_cursor`. Pass that
cursor as `--cursor` with the same filters to fetch older events.
Use `--output table` for a summary with the next cursor on standard error.
The command requires a HeteroCloud server with audit history pagination.

## Service CLI

The `heterocloud` binary manages Flow services, Flash containers, and Syouyu
buckets through the same IAM-authorized API used by the console.

For guided installation, open **CLI setup** (`/cli`) in your HeteroCloud
console and choose **ChatGPTでセットアップ**. The launcher prepares a desktop-app
prompt for the current console origin and organization. It covers OS and CPU
detection, checksum verification, PATH installation, Claude Code and Codex skill
installation, device-code login, and an authenticated status check. Secrets are never embedded in the launch URL. The
same prompt can be copied when the desktop-app protocol is unavailable.

Install the matching archive and adjacent checksum from the
[latest release](https://github.com/IPA-CyberLab/IPA-RS-HeteroCloud/releases/latest).
For Linux x64, extract `heterocloud-v0.1.97-linux-x64.tar.gz`, verify it with
`sha256sum -c`, then install the binary:

```sh
sha256sum -c heterocloud-v0.1.97-linux-x64.tar.gz.sha256
tar -xzf heterocloud-v0.1.97-linux-x64.tar.gz
sudo install -m 0755 heterocloud /usr/local/bin/heterocloud
heterocloud --version
```

The release publishes native x64 and ARM64 builds for all three supported
operating systems:

- `heterocloud-v0.1.97-linux-x64.tar.gz`
- `heterocloud-v0.1.97-linux-arm64.tar.gz`
- `heterocloud-v0.1.97-macos-x64.tar.gz`
- `heterocloud-v0.1.97-macos-arm64.tar.gz`
- `heterocloud-v0.1.97-windows-x64.zip`
- `heterocloud-v0.1.97-windows-arm64.zip`

Linux archives are statically linked so they do not depend on the host's glibc
version.

Update an installed CLI with `heterocloud update`; `heterocloud update --check`
only checks the installed and latest stable versions. Releases cover Linux,
macOS and Windows on x64/ARM64, and the updater verifies SHA-256 before replacing
the executable. Older clients without this command need the manual install once.
Normal commands show available updates on stderr after execution, using a six-hour
cache; offline checks do not fail commands. Set `HETEROCLOUD_NO_UPDATE_CHECK=1`
to disable notices in automation. `update --force` reinstalls the same release
without downgrading. On Windows, the previous executable is retained as
`heterocloud.previous.exe` because a running image cannot be overwritten directly.

```sh
export HETEROCLOUD_ENDPOINT=https://cloud.example.com
export HETEROCLOUD_ORGANIZATION_ID=0198a118-073f-79e4-9ca4-0c1c2501c031

heterocloud auth login --device-code
heterocloud auth status

heterocloud flow create --file examples/cli/flow.json
heterocloud flash list --output table
heterocloud syouyu get 0198a118-073f-79e4-9ca4-0c1c2501c031
```

`auth login --device-code` displays a short verification URL and code. Open the
URL in a browser, sign in through the configured identity provider, enter the
code on the page, and explicitly approve the CLI. The resulting
organization-bound token is stored with mode `0600` on Linux/macOS and a
current-user ACL on Windows. Run `heterocloud auth logout` to revoke it.
Service-account API keys remain available for non-interactive automation via
`HETEROCLOUD_API_KEY_FILE`; bind only the required `realtime:*`, `flash:*`, or
`syouyu:*` actions and keep the key out of shell history and source control.

Create and update commands accept `-` for stdin and wait until the service is
ready. Delete requires `--yes` and waits until the resource is absent. Use
`--no-wait` for automation that monitors the returned state separately. The
first login requires an API origin. Later commands use the saved origin unless
`HETEROCLOUD_ENDPOINT` or `--endpoint` selects another profile. It must use HTTPS unless
`--allow-insecure-http` is explicitly enabled for a private lab. JSON manifests for each service are under
[`examples/cli`](examples/cli). Flash autoscaling, endpoint modes, quota reservation,
weekly CPU/memory/GPU runtime metering, cost-management views, and the scoped
OpenAPI schema are documented in [Flash API](docs/FLASH_API.md).

Terraform users can manage the same resources with the separate
[`IPA-CyberLab/IPA-RS-HeteroCloud-Terraform-Provider`](https://github.com/IPA-CyberLab/IPA-RS-HeteroCloud-Terraform-Provider)
provider.

To exercise every CLI subcommand against isolated API and DNS command fixtures:

```sh
cargo build --locked -p heterocloud-cli
python3 scripts/tests/cli_audit.py --binary target/debug/heterocloud \
  --report /tmp/heterocloud-cli-audit.json
```

The Linux release job runs this audit before publishing the CLI archive. It does
not change production DNS or resources; authenticated live checks are reported
separately in [the live audit](docs/CLI_LIVE_AUDIT_2026-09-07.md).

## Public DNS onboarding

The `heterocloud` CLI publishes node-scoped `cloud-<node>` management names
and four cluster-scoped multi-address names: the canonical console domain,
`flow.<domain>`, `registry.<domain>`, and `s3.<domain>`. It discovers the public IPv4 addresses from the
HeteroNetwork-backed Flow TURN `LoadBalancer` Service by default.

For automatic DNS, `dns reconcile` installs a pinned ExternalDNS controller
and applies a provider-neutral `DNSEndpoint`. Node-scoped records remain in
that CRD. The canonical console RRset follows the addresses reported by its
HTTPRoute parent Gateway, while the unified Flow and registry RRsets follow
their annotated LoadBalancer Services. Syouyu's path-style S3 endpoint also
follows the public Gateway. Node failure and recovery therefore
remove and restore every cluster-scoped service address without rerunning the
CLI. The provider is an adapter, so
the same desired records work with Cloudflare, AWS, Google, RFC2136, or an
ExternalDNS webhook without putting provider API calls in HeteroCloud.
The command requires Helm 3, `kubectl`, and cluster permissions to manage a
namespace, the ExternalDNS CRD, and its RBAC resources.

For Cloudflare, create an API token limited to `Zone:Read` and `DNS:Edit` for
the parent zone. Store it without a trailing newline in a private file; do not
put it in a shell argument or `.env` file:

```bash
mkdir -p "$HOME/.config/heterocloud"
umask 077
read -r -s -p "Cloudflare API token: " CF_API_TOKEN
printf '%s' "$CF_API_TOKEN" > "$HOME/.config/heterocloud/cloudflare-token"
unset CF_API_TOKEN

heterocloud dns reconcile \
  --domain heterocloud.example.com \
  --managed-zone example.com \
  --provider cloudflare \
  --credential-file \
    CF_API_TOKEN="$HOME/.config/heterocloud/cloudflare-token" \
  --http-edge-property \
    external-dns.alpha.kubernetes.io/cloudflare-proxied=true \
  --kubeconfig /path/to/admin.conf
```

This creates the dynamically reconciled canonical
`heterocloud.example.com` console and identity RRset, node-specific
`cloud-a/b/c` records, and dynamic Flow and private OCI registry RRsets
containing every healthy public gateway address.
The unified Flow name covers HTTPS, WebSocket, LiveKit, STUN, and TURN client
configuration; the protocol selects the service port. In this Cloudflare
deployment only the canonical console and identity endpoint is proxied.
`flow`, `registry`, `s3`, and node-specific records remain DNS-only because Cloudflare's HTTP
proxy cannot carry the complete RTC and TURN protocol surface. Other
providers can use their equivalent `--http-edge-property` without changing
the desired record set. ExternalDNS uses a TXT ownership registry and is
restricted to HeteroCloud-labelled resources. `--managed-zone` optionally
limits provider discovery to the authoritative parent zone; omit it when the
provider account or workload identity is already scoped to exactly one zone.

Provider authentication may instead use workload identity or a Secret that
already exists in the controller namespace:

```sh
heterocloud dns reconcile \
  --domain heterocloud.example.com \
  --managed-zone example.com \
  --provider aws \
  --provider-values /secure/external-dns-aws-values.yaml \
  --kubeconfig /path/to/admin.conf

heterocloud dns reconcile \
  --domain heterocloud.example.com \
  --managed-zone example.com \
  --provider webhook \
  --credential-secret DNS_API_TOKEN=provider-credentials:api-token \
  --provider-values /secure/external-dns-webhook-values.yaml \
  --kubeconfig /path/to/admin.conf
```

`--provider-values` is for non-secret Helm configuration. Pass provider
secrets with `--credential-file`, an existing Secret, or workload identity.
Use `--provider-arg=--name=value` for non-secret provider flags. Run with
`--dry-run` to inspect the sanitized controller configuration and
`DNSEndpoint` before applying it. Re-running the command is idempotent and
reconciles address changes.

ExternalDNS does not support leader election, so the chart intentionally runs
one writer. The generated Pod uses the `system-cluster-critical` priority and
15-second `NotReady`/`Unreachable` eviction tolerations so Kubernetes replaces
that writer on a surviving control-plane node after a machine failure. Override
the delay with `--controller-failover-seconds` when the cluster's node-failure
detection policy requires a different value.

The controller uses the in-cluster Kubernetes Service by default. This is the
recommended HA path because it follows the surviving API servers. If the
cluster Service IP is not usable, configure an explicit HA virtual endpoint;
never point ExternalDNS at one control-plane node:

```sh
heterocloud dns reconcile \
  --domain heterocloud.example.com \
  --managed-zone example.com \
  --provider cloudflare \
  --credential-secret CF_API_TOKEN=cloudflare-credentials:api-token \
  --controller-node-selector node-role.kubernetes.io/control-plane= \
  --controller-dns-policy Default \
  --controller-kube-api-server https://k8s-api.heteronetwork.internal:7443 \
  --kubeconfig /path/to/admin.conf
```

The generated ConfigMap contains the API URL and references to the Pod's
projected service-account CA and token files. The service-account token itself
remains in the Kubernetes-managed volume and is never stored in the ConfigMap.
The explicit URL must remain reachable when any two control-plane nodes are
offline; a node-scoped URL makes DNS reconciliation a single point of failure.

For manual DNS onboarding, generate a copy-paste-ready zone block:

```sh
heterocloud dns records \
  --domain heterocloud.example.com \
  --kubeconfig /path/to/admin.conf
```

Paste the complete BIND-compatible output into the provider's zone importer.
When Kubernetes discovery is not available, provide every public address
explicitly to either `dns records` or `dns reconcile`:

```sh
heterocloud dns records \
  --domain heterocloud.example.com \
  --public-ip 192.0.2.10 \
  --public-ip 192.0.2.11 \
  --public-ip 192.0.2.12
```

Documentation-range and private addresses are rejected unless
`--allow-non-public` is explicitly set for a lab. After publishing the
records, run the verification command printed at the bottom of the generated
zone block. It checks every A record and fails on missing, extra, IPv6, or
incorrect destinations. `--format table` and `--format json` are available
for providers that do not accept zone imports.

Every public gateway serves the same `flow.<domain>` HTTPS host and forwards
HTTP/WebSocket traffic to the GitOps-managed Envoy Gateway through the
HeteroNetwork LoadBalancer. Envoy routes `/rtc` to the LiveKit signaling
service, `/v1/signal/*` to Flow signaling, and other public paths to the Flow
API. The Flow API, signaling, and LiveKit signaling Services remain private
ClusterIP Services; the Envoy Gateway applies the shared source-IP rate limit
before forwarding. Each Caddy instance obtains its own certificate. Because an
ACME HTTP-01 request can arrive at any address in the RRset, unknown challenge
tokens are forwarded around a bounded gateway ring over HeteroNetwork.
TLS-ALPN validation is disabled for this host. Port 80 must therefore be
reachable between adjacent gateway VPN addresses, and all gateway Caddyfiles
must be deployed before switching DNS to the unified RRset.

## Development

Prerequisites are Rust 1.96.1, Node.js 24, PostgreSQL 17+, and Lean 4.32.2.

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings

cd lean
lake build

cd ../apps/console
npm ci
npm test
npm run build
```

Create root-only local secret files and start PostgreSQL before launching the
API:

```sh
printf '%s\n' 'postgres://heterocloud:password@127.0.0.1/heterocloud' \
  > /tmp/heterocloud-database-url
openssl rand -base64 48 > /tmp/heterocloud-csrf-key
openssl rand -base64 48 > /tmp/heterocloud-flow-access-secret
chmod 600 /tmp/heterocloud-database-url /tmp/heterocloud-csrf-key \
  /tmp/heterocloud-flow-access-secret

cargo run -p heterocloud-api -- \
  --database-url-file /tmp/heterocloud-database-url \
  --csrf-key-file /tmp/heterocloud-csrf-key \
  --flow-access-secret-file /tmp/heterocloud-flow-access-secret \
  --flow-public-endpoints http://localhost:8090 \
  --public-origin http://localhost:8080 \
  --secure-cookie=false \
  --console-dir apps/console/dist
```

Bootstrap configuration is accepted only as a complete email/password-file
pair. Remove those settings after the first successful deployment.

## Keycloak OIDC

OIDC is optional. When enabled, configure all four settings together. The
client secret is accepted only through a file:

```sh
printf '%s' 'replace-with-keycloak-client-secret' \
  > /tmp/heterocloud-oidc-client-secret
chmod 600 /tmp/heterocloud-oidc-client-secret

cargo run -p heterocloud-api -- \
  --database-url-file /tmp/heterocloud-database-url \
  --csrf-key-file /tmp/heterocloud-csrf-key \
  --flow-access-secret-file /tmp/heterocloud-flow-access-secret \
  --flow-public-endpoints https://flow.example.test \
  --public-origin https://heterocloud.example.test \
  --oidc-issuer-url https://id.example.test/realms/heterocloud \
  --oidc-client-id heterocloud-web \
  --oidc-client-secret-file /tmp/heterocloud-oidc-client-secret \
  --oidc-public-callback-url \
    https://heterocloud.example.test/api/v1/auth/oidc/callback
```

The equivalent environment variables are
`HETEROCLOUD_OIDC_ISSUER_URL`, `HETEROCLOUD_OIDC_CLIENT_ID`,
`HETEROCLOUD_OIDC_CLIENT_SECRET_FILE`, and
`HETEROCLOUD_OIDC_PUBLIC_CALLBACK_URL`. Configure the Keycloak client as a
confidential OpenID Connect client with Standard Flow enabled and the exact
callback URL above as a valid redirect URI. Realm self-registration remains a
Keycloak policy decision.

The browser starts login at `GET /api/v1/auth/oidc/start`. A successful
callback creates only the user, a personal organization, and its owner
membership, then issues the existing HeteroCloud server session and redirects
to `/`. Projects, services, and quota are never created by registration.

Discovery and JWKS GETs allow at most two attempts for transport failures,
timeouts, or HTTP 502/503/504. Each stage has a 10-second total deadline,
including response bodies and the 150-250 ms jittered retry delay; individual
attempts are capped at 5 seconds. Redirects, other HTTP statuses (including
408/429), malformed or oversized JSON, and validation failures are not retried.
Authorization-code token POSTs are never retried, even if the subsequent JWKS
GET fails. The callback itself is not restarted, and all issuer, endpoint,
signature, audience, nonce, state, and transaction checks remain enforced.

OIDC provider failures log fixed stage and failure-class labels, optional HTTP
status, attempt number, and elapsed milliseconds. These diagnostics do not
include provider URLs, response bodies, credentials, authorization codes,
tokens, or raw transport errors. Public error responses remain unchanged.

VPC・Flashのプライベート接続: [設定方法](docs/networking/vpc.md)

FlashタスクIAM: [ロールの設定と自動認証](docs/iam/workload-identity.md)

ロードバランサー認証: [認証なし／OIDCの設定](docs/networking/load-balancer-oidc.md)

Flash 永続ディスク: [ユーザーによるバックアップと復元](docs/flash-backups.md)

## Deployment configuration

Keep production endpoints, host inventories, runtime values, and incident evidence in access-controlled deployment storage. Supply installation-specific settings through environment variables or a private Helm values file. Public examples use documentation addresses.
