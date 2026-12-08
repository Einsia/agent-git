import json
import os
import runpy
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch


watch = runpy.run_path(str(Path(__file__).with_name("windows-runner-watch.py")))
reconcile = watch["reconcile"]
queue = watch["QUEUE"]


class RunnerDispatch(unittest.TestCase):
    def setUp(self):
        self.now = 1000
        self.power = "running"
        self.endpoint = "enabled"
        self.runner = {"id": 82, "description": watch["DESCRIPTION"], "tag_list": list(watch["TAGS"]),
                       "paused": False, "status": "online"}
        self.registry = {82: self.runner}
        self.jobs_error = None
        self.messages = []
        self.writes = []
        self.admitted = []
        self.pending = []
        self.running = []
        self.power_requests = []
        self.delay_power = False
        self.reject_pause = False
        self.release_active = False
        self.standby = {"status": "online", "paused": False}
        self.state = {}
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.path = Path(directory.name) / "state.json"
        mocks = dict(gitlab=self.gitlab, ec2=self.ec2, log=self.messages.append,
                     admit=self.admitted.append,
                     release_in_progress=lambda: self.release_active)
        settings = patch.dict(os.environ)
        settings.start()
        self.addCleanup(settings.stop)
        os.environ.pop("WINDOWS_IDLE_SECONDS", None)
        os.environ.pop("WINDOWS_CONTACT_SECONDS", None)
        context = patch.dict(reconcile.__globals__, mocks)
        context.start()
        self.addCleanup(context.stop)

    def tick(self, seconds=30):
        self.now += seconds
        if not self.path.exists():
            self.path.write_text(json.dumps(self.state))
        with patch("time.time", return_value=self.now), patch.object(sys, "argv", ["watch", str(self.path)]):
            watch["main"]()
        self.state = json.loads(self.path.read_text())

    def gitlab(self, endpoint, **update):
        if endpoint.startswith(watch["PROJECT"] + "/jobs?scope[]=pending&scope[]=running&"):
            return self.pending
        if endpoint == "runners/21":
            return self.standby
        if endpoint.startswith(watch["PROJECT"] + "/runners?"):
            return list(self.registry.values())
        if endpoint.startswith("runners/82/jobs?"):
            if self.jobs_error:
                raise RuntimeError(self.jobs_error)
            return self.running
        runner = self.registry[int(endpoint.split("/")[1])]
        if update:
            self.writes.append((runner["id"], update))
            if self.reject_pause and update.get("paused"):
                raise RuntimeError("pause rejected")
        runner.update(update)
        return runner

    def test_replacement_does_not_inherit_permission_to_unpause(self):
        self.state.update(runner_id=61, verified_id=61, pause_confirmed=True)
        self.registry[61] = dict(self.runner, id=61, status="stale")
        self.registry[62] = dict(self.runner, id=62, description="Standby")
        self.registry[63] = dict(self.runner, id=63, tag_list=[queue])
        self.runner["paused"] = True
        self.pending.append({"name": "windows:route", "id": 12})
        self.tick()
        self.assertEqual(self.state["runner_id"], 82)
        self.assertNotIn("pause_confirmed", self.state)
        self.assertFalse(self.writes)
        self.registry[61]["status"] = "offline"
        self.tick()
        self.assertEqual(self.state["runner_id"], 82)
        self.registry[61]["status"] = "online"
        with self.assertRaisesRegex(RuntimeError, "Cannot select a unique"):
            self.tick()
        self.assertFalse(self.writes)

    def test_sole_stale_registration_cannot_drain_stop_or_wake(self):
        self.runner["status"] = "stale"
        self.state.update(runner_id=82, draining=True)
        self.tick()
        self.tick(3600)
        self.tick()
        self.assertEqual(self.writes, [])
        self.assertEqual(self.power_requests, [])
        self.power = "stopped"
        self.pending.append({"name": "windows:route", "id": 11})
        self.tick()
        self.assertEqual(self.power_requests, [])
        self.assertTrue(any("stale" in message for message in self.messages))

    def test_rejected_pause_gives_no_ownership_of_manual_pause(self):
        self.tick()
        self.reject_pause = True
        with self.assertRaisesRegex(RuntimeError, "pause rejected"):
            self.tick(3600)
        self.runner["paused"] = True
        self.pending.append({"name": "windows:route", "id": 11})
        self.tick()
        self.assertTrue(self.runner["paused"])

    def test_acknowledged_start_survives_stale_power_reads_and_reports_missing_contact(self):
        self.registry[61] = dict(self.runner, id=61, status="stale")
        self.tick()
        self.power = "stopped"
        self.runner["status"] = "offline"
        self.pending.append({"name": "windows:route", "id": 11})
        self.delay_power = True
        self.tick()
        self.tick()
        self.assertEqual(self.power_requests, ["start-instances"])
        self.tick(600)
        self.assertEqual(self.power_requests, ["start-instances"] * 2)
        self.power = "running"
        self.tick(240)
        self.assertTrue(any("instance is up but the runner has not connected" in msg for msg in self.messages))
        self.assertFalse(self.admitted)

    def test_authentication_evidence_blocks_drain_writes_and_explains_recovery(self):
        self.state.update(runner_id=82, draining=True)
        self.pending.append({"name": "windows:route", "id": 12})
        self.runner.update(status="stale", token_expires_at="1970-01-01T00:00:01Z")
        self.tick()
        self.assertIn("token expired", self.messages[-1])
        del self.runner["token_expires_at"]
        self.jobs_error = "glab api failed: 403 Forbidden (HTTP 403)"
        self.tick()
        self.assertIn("jobs lookup HTTP 403", self.messages[-1])
        self.jobs_error = None
        self.runner.update(status="never_contacted", paused=True)
        self.tick()
        self.assertIn("never contacted; runner authentication token", self.messages[-1])
        self.assertFalse(self.writes)
        self.assertFalse(self.admitted)

    def test_prolonged_queue_without_contact_logs_recovery_once_per_episode(self):
        self.pending.append({"name": "windows:route", "id": 12})
        self.tick()
        hint = "docs/windows-runner.md#troubleshooting"
        self.assertFalse(any(hint in message for message in self.messages))
        self.tick(watch["UNSCHEDULABLE"])
        self.tick()
        self.assertEqual(sum(hint in message for message in self.messages), 1)
        self.pending.clear()
        self.tick()
        self.assertNotIn("unschedulable_since", self.state)
        self.running.append(10)
        self.pending.append({"name": "windows:route", "id": 13})
        self.tick()
        self.tick(watch["UNSCHEDULABLE"])
        self.assertEqual(sum(hint in message for message in self.messages), 1)

    def ec2(self, action):
        if action == "describe-instances":
            instance = {"State": {"Name": self.power}, "Tags": [{"Key": "Role", "Value": queue}]}
            instance["MetadataOptions"] = {"HttpEndpoint": self.endpoint}
            return {"Reservations": [{"Instances": [instance]}]}
        self.power_requests.append(action)
        if not self.delay_power:
            self.power = {"stop-instances": "stopped", "start-instances": "running"}[action]

    def test_idle_stop_rechecks_release_standby_and_queue_after_pause(self):
        self.tick()
        self.tick(3599)
        self.assertFalse(self.runner["paused"])
        for guard in ("release", "standby", "windows job", "always on", "unknown standby"):
            with self.subTest(guard=guard):
                self.tick(3600)
                self.assertTrue(self.runner["paused"])
                self.release_active = guard == "release"
                self.standby["status"] = "offline" if guard == "standby" else "online"
                if guard == "unknown standby":
                    del self.standby["status"]
                if guard == "windows job":
                    self.pending.append({"name": "windows:native", "id": 15, "tag_list": ["windows", "vida-windows-desktop"]})
                with patch.dict(os.environ, WINDOWS_IDLE_SECONDS="inf" if guard == "always on" else "3600"):
                    self.tick()
                self.assertFalse(self.runner["paused"])
                self.assertEqual(self.power_requests, [])
                self.release_active = False
                self.standby["status"] = "online"
                self.pending.clear()

    def test_racing_job_prevents_idle_stop_and_queued_work_wakes_drained_runner(self):
        self.tick()
        self.tick(watch["IDLE"])
        self.assertTrue(self.runner["paused"])
        self.running.append(10)
        self.tick()
        self.assertEqual(self.power, "running")
        self.assertFalse(self.runner["paused"])
        self.running.clear()
        self.tick(watch["IDLE"])
        self.tick()
        self.assertEqual(self.power, "stopped")
        self.pending.append({"name": "windows:route", "id": 11})
        self.tick()
        self.tick()
        self.assertEqual(self.power, "running")
        self.assertFalse(self.runner["paused"])
        self.assertFalse(self.admitted)

    def test_disabled_imds_reports_why_queued_work_cannot_wake_the_runner(self):
        self.tick()
        self.power = "stopped"
        self.endpoint = "disabled"
        self.pending.append({"name": "windows:route", "id": 11})
        with self.assertRaisesRegex(RuntimeError, "IMDS HttpEndpoint=disabled"):
            self.tick()
        self.assertEqual(self.power, "stopped")

    def test_only_fresh_runner_contact_admits_each_route_once(self):
        self.pending.append({"name": "windows:route", "id": 12})
        self.state["boot_since"] = self.now
        self.runner["contacted_at"] = "1970-01-01T00:16:39+00:00"
        self.tick()
        self.assertFalse(self.admitted)
        self.assertNotIn("boot_contact", self.state)
        self.runner["contacted_at"] = "1970-01-01T00:17:10+00:00"
        self.tick()
        self.runner["contacted_at"] = "1970-01-01T00:17:40+00:00"
        self.tick()
        self.assertEqual(self.state["boot_contact"], "1970-01-01T00:17:10+00:00")
        self.assertEqual(self.admitted, ["12"])
