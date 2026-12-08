"""Reconcile the native Windows queue once, from the operator host only."""

import json
import os
import subprocess
import sys
import time
from datetime import datetime, timezone
from pathlib import Path
from urllib.request import Request, urlopen


QUEUE = "agentgit-cli-windows"
TAGS = ("windows", "amd64", QUEUE)
DESCRIPTION = "AgentGit CLI Windows AWS"
IDLE = 3600
START_RETRY = 300
UNSCHEDULABLE = 240
PROJECT = "projects/dev%2Fagentgit%2Fagent-git"


def command(args, payload=None):
    result = subprocess.run(args, input=payload, capture_output=True, text=True, timeout=40)
    if result.returncode:
        raise RuntimeError(f"{args[0]} {args[1]} failed: {result.stderr.strip()}")
    return json.loads(result.stdout)


def gitlab(endpoint, **update):
    args = ["glab", "api", "--hostname", os.environ["GITLAB_HOST"], endpoint]
    if update:
        return command(args + ["-X", "PUT", "--input", "-"], json.dumps(update))
    return command(args)


def resolve_runner(verified_id):
    matches = []
    page = 1
    while True:
        runners = gitlab(f"{PROJECT}/runners?tag_list={','.join(TAGS)}&per_page=100&page={page}")
        for entry in runners:
            if entry["description"] == DESCRIPTION:
                runner = gitlab(f"runners/{entry['id']}")
                if runner["description"] == DESCRIPTION and set(TAGS).issubset(runner["tag_list"]):
                    matches.append(runner)
        if len(runners) < 100:
            break
        page += 1
    current = [runner for runner in matches if runner["status"] == "online"]
    if not current:
        current = [runner for runner in matches if runner["id"] == verified_id] or matches
    if len(current) != 1:
        raise RuntimeError(f"Cannot select a unique {DESCRIPTION} runner: {[r['id'] for r in current]}; "
                           "check registrations in docs/windows-runner.md")
    return current[0]


def timestamp(value):
    return datetime.fromisoformat(value.replace("Z", "+00:00")).timestamp()


def pending_jobs():
    page = 1
    while True:
        jobs = gitlab(f"{PROJECT}/jobs?scope[]=pending&scope[]=running&per_page=100&page={page}")
        yield from (job for job in jobs if job["name"] == "windows:route"
                    or QUEUE in job["tag_list"] or "windows" in job["tag_list"])
        if len(jobs) < 100:
            return
        page += 1


def release_in_progress():
    request = Request(os.environ["FLEET_INFRA_URL"].rstrip("/") + "/releases/trains",
                      headers={"Authorization": "Bearer " + os.environ["FLEET_INFRA_TOKEN"]})
    with urlopen(request, timeout=10) as response:
        return json.load(response)["cli"]["frozen"] is not None


def standby_can_cover():
    try:
        standby = gitlab("runners/21")
        return standby["status"] == "online" and not standby["paused"] and not release_in_progress()
    except (OSError, KeyError, ValueError, TypeError, RuntimeError, subprocess.TimeoutExpired) as error:
        log(f"idle stop deferred: cannot verify standby or CLI release round: {error}")
        return False


def ec2(action):
    return command(["aws", "ec2", action, "--instance-ids", os.environ["WINDOWS_INSTANCE_ID"],
                    "--output", "json", "--no-cli-pager"])


def log(message):
    print(datetime.now(timezone.utc).isoformat(), message, flush=True)


def admit(job):
    endpoint = f"{PROJECT}/packages/generic/windows-route/{job}/ready"
    subprocess.run(["glab", "api", "--hostname", os.environ["GITLAB_HOST"], "-X", "PUT", endpoint,
                    "--input", "-"], input="ready", text=True, check=True, timeout=40)
    log(f"AWS ready for routing job {job}")


def observe_instance(state, now):
    instance, = ec2("describe-instances")["Reservations"][0]["Instances"]
    if not any(tag == {"Key": "Role", "Value": QUEUE} for tag in instance.get("Tags", [])):
        raise ValueError("Instance is not the designated CLI Windows runner")
    power = instance["State"]["Name"]
    if power != state.get("power"):
        if power == "running" and state.get("power") in ("pending", "stopped", "stopping") and "start_requested" not in state:
            state["boot_since"] = timestamp(instance["LaunchTime"]) if instance.get("LaunchTime") else now
            state.pop("boot_contact", None)
        log(f"instance {power}")
        state["power"] = power
    if power == "running":
        state.pop("start_requested", None)
    return instance


def missing_boot_contact(state, now):
    return (state["power"] == "running" and "boot_since" in state and not state.get("boot_contact")
            and now - state["boot_since"] >= int(os.getenv("WINDOWS_CONTACT_SECONDS", UNSCHEDULABLE)))


def reconcile(state, save):
    now = int(time.time())
    jobs = list(pending_jobs())
    pending = {str(job["id"]) for job in jobs}
    if pending != set(state.get("pending", [])):
        log(f"pending jobs: {sorted(pending)}")
    state["pending"] = sorted(pending)
    state["admitted"] = sorted(pending.intersection(state.get("admitted", [])))
    instance = observe_instance(state, now)
    power = state["power"]
    save()
    try:
        runner = resolve_runner(state.get("verified_id"))
    except RuntimeError:
        state["idle_since"] = now
        save()
        if missing_boot_contact(state, now):
            log("instance is up but the runner has not connected; see docs/windows-runner.md#troubleshooting")
        raise
    runner_id = runner["id"]
    if runner_id != state.get("runner_id"):
        log(f"AWS runner registration: {state.get('runner_id')} -> {runner_id}")
        for key in ("verified_id", "pause_confirmed", "boot_contact", "idle_since", "unschedulable_since", "diagnosis"):
            state.pop(key, None)
        state["runner_id"] = runner_id
        save()
    endpoint = f"runners/{runner_id}"
    running_jobs = f"{endpoint}/jobs?status=running&per_page=1"
    expires = runner.get("token_expires_at")
    diagnosis = None
    if expires and timestamp(expires) <= now:
        diagnosis = f"runner authentication token expired at {expires}"
    elif runner["paused"] and runner["status"] == "never_contacted":
        diagnosis = "paused and never contacted; runner authentication token may be invalid or not installed"
    busy = runner.get("job_execution_status") == "active"
    if not diagnosis and not busy:
        try:
            busy = bool(gitlab(running_jobs))
        except RuntimeError as error:
            if runner["status"] != "stale" or "(HTTP 403)" not in str(error):
                raise
            diagnosis = "stale runner and jobs lookup HTTP 403; check operator access and runner authentication token"

    online = runner["status"] == "online"
    if online and power == "running" and not diagnosis:
        state["verified_id"] = runner_id
    if not runner["paused"] and state.pop("pause_confirmed", None):
        save()
    contacted = runner.get("contacted_at")
    if online and contacted and power == "running" and state.get("boot_since") and not state.get("boot_contact"):
        if timestamp(contacted) >= state["boot_since"]:
            state["boot_contact"] = contacted
            log(f"runner {runner_id} contacted GitLab at {contacted} after start")
    ready = (not diagnosis and not runner["paused"] and online and contacted
             and timestamp(contacted) >= max(now - 90, state.get("boot_since", 0)))
    diagnosis_message = diagnosis
    primary_jobs = [job for job in jobs if job["name"] == "windows:route" or QUEUE in job["tag_list"]]
    if primary_jobs and power == "running" and not busy and not ready:
        if now - state.setdefault("unschedulable_since", now) >= UNSCHEDULABLE and not diagnosis:
            diagnosis_message = "running but unschedulable"
    else:
        state.pop("unschedulable_since", None)
    if not online and not diagnosis_message:
        diagnosis_message = f"registration {runner['status']}; waiting for online contact"
    if missing_boot_contact(state, now):
        diagnosis_message = "instance is up but the runner has not connected"
        if diagnosis:
            diagnosis_message += f"; {diagnosis}"
    if diagnosis_message != state.get("diagnosis"):
        if diagnosis_message:
            log(f"runner {runner_id}: {diagnosis_message}; see docs/windows-runner.md#troubleshooting")
        state["diagnosis"] = diagnosis_message
    if diagnosis:
        state["idle_since"] = now
        save()
        return
    if pending or busy or power != "running" or not online:
        state["idle_since"] = now
    if (primary_jobs and power == "stopped" and state.get("verified_id") == runner_id
            and runner["status"] in ("online", "offline") and (not runner["paused"] or state.get("pause_confirmed"))
            and ("start_requested" not in state or now - state["start_requested"] >= START_RETRY)):
        http_endpoint = instance.get("MetadataOptions", {}).get("HttpEndpoint", "unknown")
        if http_endpoint != "enabled":
            raise RuntimeError(f"Cannot start CLI Windows runner: IMDS HttpEndpoint={http_endpoint}")
        requested = datetime.fromtimestamp(time.time(), timezone.utc)
        ec2("start-instances")
        state["start_requested"] = now
        state["boot_since"] = requested.timestamp()
        state.pop("boot_contact", None)
        save()
        log(f"start requested at {requested.isoformat()} for jobs {sorted(pending)}")
    if not online or power != "running":
        save()
        return
    idle_setting = os.getenv("WINDOWS_IDLE_SECONDS", str(IDLE))
    idle_window = float("inf") if idle_setting == "inf" else int(idle_setting)
    if idle_window <= 0:
        raise ValueError("WINDOWS_IDLE_SECONDS must be positive or inf")
    drain = not pending and not busy and now - state.setdefault("idle_since", now) >= idle_window
    if drain:
        drain = standby_can_cover()
        if not drain:
            state["idle_since"] = now
    if drain:
        if not runner["paused"]:
            if gitlab(endpoint, paused=True).get("paused") is not True:
                raise RuntimeError(f"runner {runner_id} pause was not confirmed")
            state["pause_confirmed"] = True
            save()
            log("AWS paused for idle drain")
        elif state.get("pause_confirmed") and not gitlab(running_jobs):
            ec2("stop-instances")
            log("idle stop requested after drain")
    elif state.get("pause_confirmed"):
        gitlab(endpoint, paused=False)
        state.pop("pause_confirmed")
        log("AWS runner unpaused")
    if ready:
        for job in primary_jobs:
            key = str(job["id"])
            if job["name"] == "windows:route" and key not in state["admitted"]:
                admit(key)
                state["admitted"].append(key)
                save()
    save()


def main():
    path = Path(sys.argv[1])
    state = json.loads(path.read_text()) if path.exists() else {}

    def save():
        temp = path.with_suffix(".tmp")
        temp.write_text(json.dumps(state))
        temp.replace(path)

    reconcile(state, save)


if __name__ == "__main__":
    main()
