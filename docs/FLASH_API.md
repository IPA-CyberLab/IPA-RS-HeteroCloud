# Flash Autoscaling and Endpoint Modes

The [Flash OpenAPI 3.1 contract](../contracts/api/v1/flash.openapi.json) describes
the read, create and replacement-update schemas. The API uses the same typed
`FlashSpec` validation before enqueueing provider reconciliation.

`spec.autoscaling` is optional. When present, it contains required integer
`min_replicas` and `max_replicas`, and optional integer
`target_cpu_utilization_percent` and `target_memory_utilization_percent`.
At least one non-null target is required; each target must be in `1..100`.
`min_replicas >= 1`, `max_replicas >= min_replicas`, and the existing `replicas`
value must be within these bounds. Existing per-field and tenant limits apply.
Omission or null disables autoscaling. Updates replace the entire spec.

`spec.exposure.endpoint_mode` accepts `ip` (default), `load_balancer`, or `web`.
`load_balancer` and `web` are valid only with `type: public` and
`traffic_mode: forwarded`.
Existing IP exposure rules remain unchanged, including internal exposure requiring
forwarded traffic. Autoscaling and endpoint mode are independent settings.

Fixed-service JSON is unchanged: absent autoscaling and the default `ip` endpoint
mode are omitted from serialized specs. Provider reconciliation receives the
non-default fields unchanged. Provider implementation and endpoint provisioning
remain the provider's responsibility.

## Disk allocation

`spec.ephemeral_storage_gib` is the total disk budget, including the image.
When persistent home storage is enabled, Flash normally gives up to 1 GiB of
the writable budget to the container filesystem and assigns the rest to
`/root`. Build workloads that write outside `/root` can set
`spec.rootfs_storage_gib` at creation or on update. This optional integer must be at least
1 GiB and smaller than `ephemeral_storage_gib`. The image size and at least
64 MiB of persistent storage must still fit in the total budget. The root
filesystem allocation is mutable. To increase it, increase the total budget
enough to keep the existing persistent volume; the same PVC and its data are
retained. To set `/root` directly, use optional `spec.persistent_storage_gib`.
Omission assigns the remaining budget automatically. An explicit persistent
size can leave some of the total budget unallocated for future filesystem
changes. Image + container filesystem + persistent request must fit together.

Persistent disks expand in place; shrinking is rejected because it would
discard existing storage. A resize is complete only when the PVC reports the
requested capacity. Provider status exposes `rootfs_storage_bytes`,
`persistent_storage_bytes`, `persistent_storage_capacity_bytes`, and
`storage_resize_pending`; these are allocation/capacity, not measured usage.
Invalid updates preserve the running Deployment and the existing PVC. A
container filesystem, image, CPU/memory, command or environment change can
recreate the container; `/root` survives, while files outside persistent mounts
do not. Expanding only an explicitly sized persistent disk does not roll an
otherwise unchanged container.

## Updating creation parameters

`PUT /api/v1/organizations/{organization_id}/flash/services/{id}` accepts the
same complete `spec` as creation, including image, region, replicas/autoscaling,
CPU, memory, GPU type, all disk sizes, ports, exposure/OIDC, egress, VPC
attachment, task IAM, environment/secrets, command, args and metadata. It also
accepts `name` and optional `project_id`; omission preserves the current project.
The target project must be in the same organization and any VPC must belong to
that project. Existing permissions, quotas and field-combination validation
still apply. Service ID, creation time and persistent disk identity are kept.
The update reserves resources and changes the project/spec/generation/outbox in
one transaction; rejected API requests do not change them.

Use `heterocloud flash update SERVICE_ID --file update.json`. The manifest is
`{"name":"workspace","project_id":"...","spec":{...}}` with the full spec,
not a partial patch. For example, an existing 26 GiB persistent allocation can
be retained while moving the writable filesystem from 3 to 10 GiB by setting
`ephemeral_storage_gib: 40`, `rootfs_storage_gib: 10`, and
`persistent_storage_gib: 27` (subject to the image fitting and quota approval).
The console's edit form exposes the same storage and project settings.

For a workload managed by Coder/Terraform, also change its authoritative
template/build inputs; otherwise the next Terraform apply can restore the
template's previous settings.

## Explicit stop and start

`POST /api/v1/organizations/{organization_id}/flash/services/{id}/stop` stops
every replica without deleting the Flash service, its persistent `/root`
volume, stored secrets, ports, VPC attachment, or resume configuration.
`POST .../start` starts the same service again. Both require
`flash:UpdateInstance` on that service and return HTTP 202. Repeating a request
for the already-requested state does not increment generation or enqueue more
reconciliation work. The transaction changes only the execution flag, so it
cannot overwrite a concurrent configuration edit.

```sh
heterocloud flash stop SERVICE_ID
heterocloud flash start SERVICE_ID
```

The CLI waits for completion by default; `--no-wait` returns after acceptance.
Endpoints use the configured CLI domain, organization and credentials.
For a Coder workspace, create a separate Flash service per workspace with
`replicas: 1` and internal VPC exposure, then stop/start its stable service ID.
Use `/root` for persistent home/project data (for example `HOME=/root`). Files
in the container's writable filesystem outside the persistent mount, including
an unmounted `/home/coder`, are recreated with the container on start.

`spec.stopped` is an optional boolean, defaulting to false. `replicas` and
`autoscaling` still describe the resume configuration; they do not need to be
changed to zero. Full-spec PUT updates replace this flag too: include
`stopped: true` when editing a service that must remain stopped. The console
preserves it during edits. The lifecycle endpoints avoid replacing the spec.
Internal/VPC services can be explicitly stopped; HTTP idle scaling's web-only
restriction does not apply to this operation.

The outer `state: ready` means reconciliation completed. Confirm execution
state using `spec.stopped` and `status.status.stopped`: the latter becomes true
only when all workload Pods have disappeared and any GPU reservation has been
released. While draining, the outer state remains `updating`. Stored CPU/memory
configuration is retained, but runtime usage stops accruing once replicas reach
zero; disk and allocation quota reservations remain. A stopped HTTP service
does not wake on incoming requests. Starting rechecks current quotas, GPU
access, and the VPC attachment.

The controller can stop even when OCI inspection or VPC reconciliation has
failed. It drains replicas before releasing a GPU and retains the existing
Deployment template/PVC. Image or capacity failure during the later start is
reported as a start failure and must not be treated as successful execution.

## GPU selection

`spec.gpu_type` is optional. A canonical type such as
`nvidia-geforce-gtx-1080-ti` assigns one exclusive physical GPU of that type to
the service. The API checks open/private access, while provider-reported
availability remains advisory. A request is accepted when every accessible GPU
of that type is busy; the Flash scheduler queues it until a lease is available.
GPU services currently require `replicas: 1` and, when autoscaling is enabled,
`max_replicas: 1`. Users cannot submit a node, device UUID, or other physical
identity. Omitting the field keeps the existing gVisor path. Inventory and owner
contracts are described in [GPU_ACCESS_API.md](GPU_ACCESS_API.md).

## Quota Reservation

Creation and update reserve `autoscaling.max_replicas`, or `replicas` when fixed.
This value is checked against the per-service replica ceiling and counted toward
tenant aggregate replicas, CPU (`reserved * cpu_millis`), memory
(`reserved * memory_mib`) and disk (`reserved * ephemeral_storage_gib`). Existing
autoscaled services are counted using their ceilings too. A service update replaces
its previous reservation rather than adding to it. The existing tenant/allocation
transaction locks serialize concurrent reservations; rejected writes do not change
the spec, generation or reconcile outbox. Deleting services retain existing quota
release behavior. Owner usage reports use the same reservation calculation, not
live running replica counts.

## Container logs

`GET /api/v1/organizations/{organization_id}/flash/services/{service_id}/logs`
requires the service-scoped `flash:GetLogs` IAM action, independently of the
interactive `flash:ExecInstance` permission. Without a `pod` parameter it lists
containers belonging to the service; with `pod` it returns that workload's
latest 500 lines by default, at most 256 KiB. With a pod selected, use
`tail_lines` (1–500) to cap the number of lines, `since_time` (RFC 3339,
whole-second precision) to set the earliest timestamp, and `previous=true` to
read the previously terminated container. The console accepts the start time
in the browser's local time zone. Responses disable caching. Live Kubernetes
logs can disappear when a pod is removed or its logs rotate.

```sh
heterocloud flash logs SERVICE_ID
heterocloud flash logs SERVICE_ID --pod POD_NAME --tail-lines 50 \
  --since-time 2026-12-01T12:00:00Z
```

Add `--previous` to read the previous container. Upgrade the Flash provider
before using the new filters through the management API.

## Weekly Runtime Quotas and Usage

Flash enforces three organization-shared weekly runtime limits:
`max_weekly_cpu_millicore_seconds`, `max_weekly_memory_mib_seconds`, and
`max_weekly_gpu_seconds`. The defaults divide the schedulable fleet across 30
accounts: 901.6 vCPU-hours, about 769.39 GiB-hours, and 11.2 GPU-hours per
account per week. All counters reset Monday at 00:00 UTC. A zero limit disables
that resource for the account.

The provider counts allocated resources for Ready replicas, so scale-to-zero
time is free. It stores each service's current-week counter independently from
the service resource; deleting a service therefore does not erase usage already
consumed. The authenticated tenant endpoint
`GET /api/v1/organizations/{organization_id}/flash/usage` returns totals,
current allocation, limits, and service-level history. The owner-only
`GET /api/v1/owner/cost-management` returns the same view across every cloud
account. Both console views label the values as vCPU-hours, GiB-hours, and
GPU-hours. An operator can schedule a CPU, memory and GPU rate card in the
owner console. Rates take effect at the start of the next UTC week, and a
week's rate cannot be changed after that week starts. Until a rate is set,
the currency estimate is unknown. Estimates cover only metered Flash
allocations; they are not invoices and do not include storage, network, or
other services.

Organization administrators can set a Flash weekly budget and a warning
threshold on the cost page, or use the CLI (amounts are in millionths of
the currency unit):

```sh
heterocloud flash budget get
printf '%s\n' '{"currency":"USD","amount_microunits":10000000,"warning_percentage":80}' | heterocloud flash budget set --file -
heterocloud flash budget delete --yes
```

The warning is displayed on the cost page. It does not stop workloads,
change quota limits, or send email. A budget in a different currency from the
current rate is not compared. The estimate and warning are unavailable when
the provider's usage data cannot be obtained.

## Web Publication

`web` publishes an HTTP application through a provider-managed ClusterIP Service
and HTTPRoute. It requires exactly one port with `protocol: tcp`. The application
serves HTTP on that port's `container_port`; the external endpoint is a hostname
with `port: 443` and `protocol: tcp`, opened as `https://<hostname>/` without a
custom port suffix. Wildcard TLS terminates at the parent-managed Caddy gateway,
which forwards to Envoy. The assigned spec `service_port` is not the public web
port. Existing IP and load-balancer endpoint semantics are unchanged.

Both `allowed_source_cidrs` and `denied_source_cidrs` must be omitted or empty for
`web`, including when changing an existing service to web mode. Nonempty lists
are rejected, not discarded: network-layer source ACLs cannot be assumed to
enforce original client addresses through the HTTP proxy path. Web publication
does not yet support these ACLs. Application authentication remains separate.
Egress configuration retains its existing validation and behavior.

Web publication works with fixed replicas or autoscaling; quota reservation is
unchanged. Configure it with the [web manifest](../examples/cli/flash-web.json):

```sh
heterocloud flash create --file examples/cli/flash-web.json
```

Set the example project ID and image for your environment. For replacement
updates, omit `project_id` and keep `name` and `spec`.

## Live Status on Reads

Authorized Flash detail and list GETs refresh autoscaled services using signed
`GET /internal/v1/service-instances/{id}?generation=N` with provider action
`flash.status.get`. The provider returns raw `FlashServiceStatus` JSON. Its
`observed_generation` must exactly match the service generation; malformed or
mismatched responses are not displayed as current. The response's inner
`status.status` is replaced with this live status, including `desired_replicas`,
`ready_replicas`, `phase` and `endpoints`. Fixed services are returned unchanged.

Refresh is response-only: GET never calls provider PUT, writes the database,
changes lifecycle state/generation, or enqueues reconciliation. A temporary
provider `provisioning` phase during HPA scaling does not reset HeteroCloud's
stored `ready` lifecycle state. Deleting services are not queried.

Each detail refresh has a two-second deadline. Lists preserve order, use at most
four concurrent provider requests, and share one absolute two-second refresh
budget including queue time, regardless of list size (the current list query has
no pagination limit). This budget covers provider refresh, not authentication or
the database query.

On timeout, unavailable provider configuration, non-success HTTP, malformed JSON,
or generation mismatch, the API still returns the service/list successfully.
The inner status has `live_status_unavailable: true`; `desired_replicas` and
`ready_replicas` are removed. Cached endpoints and other cached status fields may
remain, but are not guaranteed current. Clients must not substitute requested
replicas for missing current counts. Success removes the unavailable marker.

## CLI

The CLI uses JSON manifests, with no separate replica or exposure flags:

```sh
heterocloud flash create --file examples/cli/flash-autoscaling.json
```

Set the project ID and image for your environment before submitting. The separate
[fixed example](../examples/cli/flash.json) remains unchanged. For `flash update`,
use a manifest with `name` and `spec` only (no `project_id`). The autoscaling example
reserves four replicas, 4000 millicores, 8192 MiB memory and 40 GiB disk.

## Persistent disk backups

See [self-service backups and restore](flash-backups.md) for console, CLI, API, IAM and retention semantics. Backups outlive their source services; restores create a new stopped private service and never overwrite the original disk.
