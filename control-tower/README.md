# Control Tower

Control Tower runs isolated computer-use jobs on disposable Google Compute Engine (GCE) VMs. For each submitted job, Control Tower boots a fresh VM from a configured worker profile, registers the VM's private IP with Friendzone (so the guest can call LLM and GitHub APIs without holding real credentials), relays the guest's `qbt` Observatory WebSocket to the operator's browser, accepts a zstd result archive, and deletes the VM and its boot disk when the job finishes, fails, times out, or is cancelled.

An on-disk ledger (`data_dir`) persists active jobs across restarts so a restarted controller resumes provisioning, monitoring, and cleanup without leaking VMs. For a complete production setup on GCE, see [the GCE deployment playbook](GCE-PLAYBOOK.md).

## Quick start

Build the `control-tower` binary and the static Observatory UI from the repository root:

```sh
cargo build --release -p control-tower
cd observatory
bun install --frozen-lockfile
bun run build:tower
cd -
```

Copy `control-tower/config.example.yaml` outside the repository and edit its settings:

- `operator_addr`: Loopback address (`127.0.0.1:8090`) for the operator web UI (`/tower`) and CLI.
- `worker_addr`: Private IP and port (`10.0.0.2:8091`) reachable by worker VMs for artifact uploads and completion callbacks. Control Tower passes `http://<worker_addr>` to each VM in instance metadata.
- `data_dir` and `ui_dir`: Paths to the private ledger directory and `observatory/build` (resolved relative to the YAML file).
- `cloud`: GCE `endpoint` (`https://compute.googleapis.com`) and `project`. Control Tower authenticates with Application Default Credentials (the controller VM's attached service account on GCE, or `gcloud auth application-default login` locally).
- `worker_profiles`: Named VM templates specifying `source_image`, `zone`, `machine_type`, `subnetwork`, `disk_gb`, `observatory_port`, `network_tags`, and extra `metadata`.

Start the server:

```sh
control-tower --config /etc/control-tower/config.yaml serve
```

Forward the operator port over SSH and open `http://127.0.0.1:8090/tower`:

```sh
ssh -N -L 8090:127.0.0.1:8090 operator@controller-host
```

Submit and manage jobs from the web UI or the CLI:

```sh
control-tower --config /etc/control-tower/config.yaml submit \
  --worker-profile windows --title "QA checkout" --source cron \
  --prompt /srv/jobs/prompt.txt --setup-script /srv/jobs/setup.ps1
control-tower --config /etc/control-tower/config.yaml list
control-tower --config /etc/control-tower/config.yaml cancel JOB_UUID
control-tower --config /etc/control-tower/config.yaml retry JOB_UUID
control-tower --config /etc/control-tower/config.yaml delete JOB_UUID
```

`submit` prints the job UUID before sending the request. Pass `--id UUID` to retry an uncertain submission idempotently.

## Worker VM contract

Control Tower sets four GCE custom metadata keys on each worker VM (`ct-<uuid_without_hyphens>`):

| Key | Value |
| --- | --- |
| `control-tower-job-id` | Job UUID |
| `control-tower-worker-url` | `http://<worker_addr>` callback origin |
| `control-tower-prompt` | UTF-8 task prompt |
| `control-tower-setup-script` | UTF-8 setup script |

The worker image boots, waits for Friendzone approval, runs the setup script and Cline task against a local `qbt serve` instance, optionally uploads one `.tar.zst` result archive, and reports completion directly to `control-tower-worker-url` (bypassing proxies so the controller sees the worker's private source IP):

```sh
curl --fail --noproxy '*' -X POST --data-binary @results.tar.zst \
  "$CONTROL_TOWER_WORKER_URL/jobs/$CONTROL_TOWER_JOB_ID/artifact"
curl --fail --noproxy '*' -X POST -H 'Content-Type: application/json' \
  --data '{"outcome":"completed"}' \
  "$CONTROL_TOWER_WORKER_URL/jobs/$CONTROL_TOWER_JOB_ID/complete"
```

Use `"failed"` instead of `"completed"` when the task fails. Once `/complete` returns `202 Accepted`, Control Tower removes the Friendzone guest and deletes the VM and its boot disk.

For Windows worker images, [`control-tower/worker/worker.ps1`](worker/worker.ps1) provides PowerShell 7 functions (`Read-QwanbanWorkerMetadata`, `Wait-QwanbanFriendzoneApproval`, `Initialize-QwanbanWorkerJob`, and `Complete-QwanbanWorkerJob`) that implement this lifecycle end-to-end.

## Security and network isolation

The operator listener (`operator_addr`) must bind to loopback; the worker listener (`worker_addr`) binds to the controller's private VPC IP on a separate port and exposes only `/jobs/{id}/artifact` and `/jobs/{id}/complete`.

Enforce these rules in the cloud network (see [GCE-PLAYBOOK.md](GCE-PLAYBOOK.md) for exact `gcloud` and `nftables` commands):

- **Worker VMs**: No external IP, no attached service account, no IP forwarding, and no Cloud NAT. VPC firewall rules allow workers to reach only the controller's Friendzone proxy (`8080`), Friendzone bootstrap (`8082`), and Control Tower worker port (`8091`), blocking worker-to-worker and direct internet traffic.
- **Controller VM**: Only the controller holds GCE IAM permissions to create, inspect, and delete worker VMs and disks. An `nftables` UID rule prevents the `friendzone` user from connecting to loopback, RFC 1918 private addresses, or the GCE metadata server when resolving guest proxy requests.

## Configuration reload and job recovery

Control Tower polls its YAML file every second and applies changes to `worker_profiles`, `cloud`, `friendzone_url`, and `limits` to new jobs without a restart. Changing `operator_addr`, `worker_addr`, `data_dir`, or `ui_dir` requires restarting the service.

- **Retries and blocked jobs**: Transient GCE or Friendzone errors back off for 5, 10, 20, and 40 seconds before marking a job `blocked`. Auth or permission errors mark the job `blocked` immediately. After fixing the underlying issue, run `control-tower retry JOB_UUID` (or click **Retry** in the UI) to resume the job.
- **Cancel and delete**: `cancel` stops an active job and deletes its VM and Friendzone guest. `delete` removes a finished job and its archive immediately, or cancels an active job and removes the ledger entry once cleanup finishes.

## Tests

Run the Rust, PowerShell worker, and Playwright UI tests from the repository root:

```sh
cargo test -p control-tower
pwsh -NoProfile -File control-tower/worker/test-worker.ps1
cd observatory
bunx playwright test --config playwright.tower.config.ts
cd -
```