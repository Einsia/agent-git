# CLI native Windows dispatch

The native test and package jobs request `windows`, `amd64` and a backend
tag selected before child pipeline creation. The AWS primary has all three tags
`windows`, `amd64`, `agentgit-cli-windows` and the exact description
`AgentGit CLI Windows AWS`. The watcher resolves that identity on every tick.
Only a unique online match can be paused, unpaused or drained. Offline entries
can coexist with that match. If two entries are online, the watcher reports
their IDs and waits. An empty jobs list on a stale registration cannot
establish that the instance is idle. Runner 21 is
the shared ECS standby; its other tags, pause state and unrelated jobs do not
belong to this queue. Windows cross-lint and tool preparation still run on Linux.

Run `scripts/windows-runner-watch.py /absolute/path/to/state.json` from a
single mini launchd agent at a 30-second interval, with RunAtLoad. Install a
reviewed copy outside the checkout, never code from an incoming pipeline.
The state directory must persist between invocations. Configure `PATH` for
`glab` and `aws`, `GITLAB_HOST`, `GLAB_CONFIG_DIR` for the existing runner
operator, `AWS_PROFILE`, `AWS_REGION`, and `WINDOWS_INSTANCE_ID`. The instance
must carry `Role=agentgit-cli-windows`. No credential belongs in GitLab jobs.
The state file records the observed `runner_id`, the ID verified online while
the instance was running, and any pause GitLab confirmed for that registration.
The watcher treats a legacy `draining` flag as insufficient evidence to undo a
pause. On upgrade, check any existing pause with the operator. A replacement
establishes its own identity and pause ownership.

Queued primary work wakes the stopped instance if the previously verified
registration is online or offline and available for use. A stale or unknown
registration only produces diagnostics. Before starting, the watcher
checks that IMDS is enabled for EC2Launch. A disabled or unknown endpoint leaves
the instance stopped and reports an error to the agent's stderr; the ECS fallback
still applies. The watcher does not change metadata options or attach an IAM profile.
An accepted start suppresses further requests for five minutes while EC2 still
reports stopped. After EC2 returns to running and the registration comes online,
the watcher can reopen the runner it drained. The Windows runner service
must start at boot. Fresh GitLab contact after boot admits the routing job
via a job-specific Generic Package receipt. Without a receipt within five
minutes, the router selects the existing ECS tag `vida-windows-desktop`,
even if mini or EC2 is unavailable. If GitLab contact is missing after
`WINDOWS_CONTACT_SECONDS` (default 240), the watcher logs "instance is up but
the runner has not connected" with the troubleshooting path.

Keep `WINDOWS_IDLE_SECONDS=inf` on mini throughout the always-on observation
period. For finite operation the setting accepts positive whole seconds and
defaults to 3600. After that quiet interval, the watcher checks for pending or
running project Windows jobs (including ECS routes), reads standby runner 21,
and checks the CLI release round before pausing. On a later tick it checks
again before requesting a stop. Windows work, an unfinished round, an offline
or paused standby, or unavailable guard data keeps the instance running. The
watcher only reads the standby. A manual pause stays in place.

Finite operation requires the operator service to have a working read of
`GET /releases/trains` via `FLEET_INFRA_URL` and `FLEET_INFRA_TOKEN`.
The watcher consults `cli.frozen` at drain time. The always-on setting skips
the release lookup. Keep credentials outside the checkout and state file.

Queue and boot time precede the GitLab execution timeout (90 minutes for the
test and 65 minutes for packaging). Standby pickup also depends on ECS capacity.
Use an API or web pipeline on main with `AGIT_CHECK_WINDOWS=1` to exercise both
native jobs on the merged configuration. Record job IDs, runner IDs and UTC
timestamps alongside the watcher's stop/start log. Measure readiness from the
start request to the first post-start GitLab contact observed by the watcher,
and pickup from the same request to the first native job's `started_at`.
EC2 running is not job pickup.

## Troubleshooting

Keep the allowlisted Elastic IP (EIP) associated with the Windows instance
across stops and starts. Without the EIP the public source IP can change;
GitLab's edge rejects requests from outside the allowlist. Verify the EIP
association before interpreting a job-poll HTTP 403 as a token failure.

Use the SSM instance role for remote diagnostics. With the configured region,
profile, SSM agent and operator session access, run
`aws ssm start-session --target "$WINDOWS_INSTANCE_ID"`. Inside Windows,
check `Get-Service gitlab-runner` and inspect recent runner events with
`Get-WinEvent -FilterHashtable @{LogName='Application'; ProviderName='gitlab-runner'} -MaxEvents 30`.
Look for a rejected `POST /api/v4/jobs/request`. A 403 on the watcher's
runner jobs *lookup* concerns its GitLab operator identity, not the runner
token. A paused registration with no contact can also mean the service
never started. Check service, EIP and registration before replacing anything.

For an expired authentication token, rebuild the runner registration: create
a replacement with the same description and tags, register the Windows service
with its new authentication token, and verify fresh contact and job pickup on
the replacement ID. Stop the old runner manager from polling. Once its jobs
finish, verify that only the replacement is online with the matching tags
and description before retiring the superseded registration by its old ID.
Unpausing cannot renew an expired token. Do not put tokens in the watcher
state or logs. The watcher neither rotates credentials nor changes IAM or EIP
configuration. It reports prolonged queued work without a schedulable runner
in its local log, without messaging the group.

On mini, inspect `launchctl print gui/$(id -u)/com.agentgit.cli-windows-watch`
and the agent's stdout/stderr. To roll back, unload the launch agent, start the
AWS instance, unpause the verified AWS primary and revert the CI routing change. A route is
fixed once its child is created: if the chosen host is subsequently lost,
retry the routing job and then the downstream trigger after checking that no
native job is still running. Never pause the shared ECS runner.
