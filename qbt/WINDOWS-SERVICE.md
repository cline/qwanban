# Windows Secure Desktop Service (`qbt service`)

`qbt serve` runs in the interactive user's session, so Windows blocks it from reading or injecting input into the `Winlogon` secure desktop when User Account Control (UAC) prompts appear. To let the agent see and interact with UAC prompts, install `qbt service` as a `SYSTEM` service: when `qbt serve` connects to `\\.\pipe\qbt-v1`, the service spawns an authenticated `qbt worker` process attached to `winsta0\winlogon` in the user's session and hands the worker pipe handle to the client.

**Security warning**: Running `qbt service` grants the agent (and any local interactive process) administrator / `SYSTEM` ("root") authority on the machine because it can view and approve UAC elevation prompts on the secure desktop. Install `qbt service` only on isolated, disposable VMs dedicated to testing, and install `qbt.exe` in an administrator-owned directory (`C:\Program Files\qwanban\`) that ordinary users cannot modify.

## How it works

1. **Service listener (`\\.\pipe\qbt-v1`)**: `qbt service` runs under the Windows Service Control Manager (SCM) in Session 0 as `NT AUTHORITY\SYSTEM`. The service binds `\\.\pipe\qbt-v1` with an ACL that grants `SYSTEM` and `LocalService` full control and interactive users (`IU`) read access, rejecting remote clients.
2. **Per-worker pipe and nonce handshake**: When a local client connects to `\\.\pipe\qbt-v1`, the service creates a single-instance overlapped named pipe (`\\.\pipe\qbt-worker-<pid>-<n>`) restricted to `SYSTEM`, generates a 128-bit random hex nonce, and spawns `<current_exe> worker <pipe_name> <nonce>` as `SYSTEM` in the client's session with `lpDesktop = "winsta0\\winlogon"`.
3. **Handle handoff (`DuplicateHandle`)**: Once the worker connects to the worker pipe and writes the nonce, the service duplicates the server pipe handle into the client process (`DuplicateHandle`), closes the service's copy of the handle, and writes one JSON status line containing `worker_pid` and `worker_pipe_handle`.
4. **Desktop switch hook and transparent PAL routing**:
   - Inside the worker, a `SetWinEventHook(EVENT_SYSTEM_DESKTOPSWITCH, ...)` thread listens for desktop switches. When `Winlogon` begins receiving input (`UOI_IO`), the worker captures a screenshot and sends a `desktop_switched` event (`active: true`) to `qbt serve`, which records the event and screenshot in the journal.
   - Inside `qbt serve`, `pal::screenshot()` and input functions check `UOI_IO` on the current thread's desktop. When the normal `Default` desktop is active, calls execute locally in-process; when `Default` loses input to `Winlogon`, calls route over the worker pipe.
5. **Shutdown**: Closing the client's pipe handle causes the worker to see pipe EOF and exit. Stopping the `Qbt` service (`SERVICE_CONTROL_STOP` or `SERVICE_CONTROL_SHUTDOWN`) terminates any tracked worker processes before reporting `SERVICE_STOPPED`.

## Install and test on a Windows VM

From an elevated PowerShell prompt, register the `Qbt` service pointing at `qbt.exe`:

```powershell
$exe = 'C:\Program Files\qwanban\qbt.exe'
New-Service -Name Qbt -BinaryPathName ('"{0}" service' -f $exe) `
  -StartupType Manual -Credential ([pscredential]::new('NT AUTHORITY\SYSTEM', [securestring]::new()))
Start-Service Qbt
```

1. From an interactive user shell, run `& $exe service-status`. Verify the command prints a JSON line with `version: 1`, `service_pid`, `worker_pid`, and `worker_pipe_handle`, then waits for desktop switch events.
2. Trigger a UAC prompt (for example, `Start-Process cmd -Verb RunAs`) and dismiss it. Verify `service-status` prints `desktop_switched` JSON lines with `active: true` (including a base64 PNG screenshot) and `active: false`.
3. Stop the service from the elevated shell with `Stop-Service Qbt` (or remove it with `sc.exe delete Qbt`).

To run the automated pipe, nonce, handle-duplication, and worker-termination tests without installing the service:

```powershell
cargo test -p qbt --bin qbt windows_service
```

## Windows Application log

`qbt service` and `qbt worker` log to the Windows **Application** event log under provider `Qbt` with event IDs `1000` (ready), `1001` (stopped), `1002` (error), `1003` (panic), and `1004` (info).

To query recent events in PowerShell without registering an event message DLL:

```powershell
Get-WinEvent -LogName Application -FilterXPath "*[System[Provider[@Name='Qbt']]]" -MaxEvents 20 |
    Select-Object TimeCreated, Id, @{ Name = 'Text'; Expression = { $_.Properties[0].Value } }
```

To make Event Viewer render descriptions, register the `Qbt` event source once from an elevated PowerShell prompt:

```powershell
$source = 'HKLM:\SYSTEM\CurrentControlSet\Services\EventLog\Application\Qbt'
$messages = Join-Path $env:WINDIR 'Microsoft.NET\Framework64\v4.0.30319\EventLogMessages.dll'
New-Item -Path $source -Force | Out-Null
New-ItemProperty -LiteralPath $source -Name EventMessageFile -PropertyType String -Value $messages -Force | Out-Null
New-ItemProperty -LiteralPath $source -Name TypesSupported -PropertyType DWord -Value 5 -Force | Out-Null
```