#!/usr/bin/env python3
"""Measure offline publication preparation of one complete local session history."""

import argparse
import json
import os
from pathlib import Path
import statistics
import sqlite3
import shutil
import tempfile
import subprocess
import time


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--source", type=Path, required=True)
    parser.add_argument("--branch", default="session")
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--privacy-home", type=Path,
                        default=Path(os.environ.get("AGIT_HOME", str(Path.home() / ".agit"))),
                        help="Read-only dependency source; each run uses a disposable private copy")
    parser.add_argument("--runs", type=int, default=3)
    parser.add_argument("--seeded", action="store_true", help="Dependency source already contains complete-input placeholder identities")
    parser.add_argument("--candidate-first", action="store_true")
    args = parser.parse_args()
    if not 1 <= args.runs <= 10:
        parser.error("runs must be between 1 and 10")
    binary = args.binary.resolve(strict=True)
    source = args.source.resolve(strict=True)
    dependency_home = args.privacy_home.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="agit-bench-seed-") as private:
        privacy_home = Path(private) / "home"
        privacy_home.mkdir(mode=0o700)
        for name in ["privacy", "credentials", "config.json", "secret-filter", "privacy-policy-sources.json"]:
            origin = dependency_home / name
            if origin.is_dir():
                shutil.copytree(origin, privacy_home / name)
            elif origin.is_file():
                shutil.copy2(origin, privacy_home / name)
        for copied in privacy_home.rglob("*.sqlite"):
            origin = dependency_home / copied.relative_to(privacy_home)
            copied.unlink()
            for suffix in ["-wal", "-shm"]:
                Path(str(copied) + suffix).unlink(missing_ok=True)
            with sqlite3.connect(origin.as_uri() + "?mode=ro", uri=True) as reader, \
                 sqlite3.connect(copied) as writer:
                reader.backup(writer)
        for path in privacy_home.rglob("*"):
            if path.is_file():
                path.chmod(0o600)
        benchmark(args, binary, source, privacy_home)


def benchmark(args, binary, source, privacy_home):
    output = args.output.resolve()
    output.mkdir(mode=0o700, parents=False, exist_ok=False)
    env = os.environ.copy()
    env.update(AGIT_HOME=str(privacy_home), AGIT_AUTO_PUSH="1", AGIT_TUI="0",
               AGIT_SECRETS_KEYSTORE="file", AGIT_USE_SYSTEM_GIT="1", CI="1")
    env.pop("AGIT_SESSION", None)
    env.pop("AGIT_TEST_PRIVACY_WORKER", None)
    if not args.seeded:
        print("Seeding placeholder identities from the complete final snapshot (not timed)", flush=True)
        warm_source = output / "identity-seed-source"
        git_env = dict(env, GIT_NO_LAZY_FETCH="1", GIT_ALLOW_PROTOCOL="file",
                       GIT_AUTHOR_NAME="Local preparation", GIT_AUTHOR_EMAIL="local@offline.invalid",
                       GIT_COMMITTER_NAME="Local preparation", GIT_COMMITTER_EMAIL="local@offline.invalid")
        subprocess.run(["git", "clone", "--no-hardlinks", "--no-checkout", "--single-branch",
                        "--branch", args.branch, "--", str(source), str(warm_source)],
                       env=git_env, check=True, capture_output=True)
        tree = subprocess.check_output(["git", "-C", str(warm_source), "rev-parse", args.branch + "^{tree}"], env=git_env).decode().strip()
        commit = subprocess.run(["git", "-C", str(warm_source), "commit-tree", tree],
                                input=b"Unmeasured complete-snapshot identity seed\n", env=git_env,
                                check=True, capture_output=True).stdout.decode().strip()
        subprocess.run(["git", "-C", str(warm_source), "update-ref", "refs/heads/" + args.branch, commit],
                       env=git_env, check=True, capture_output=True)
        common = Path(subprocess.check_output(["git", "-C", str(source), "rev-parse", "--path-format=absolute", "--git-common-dir"], env=git_env).decode().strip())
        policy = common / "agit" / "privacy-policy.json"
        if policy.is_file():
            destination = warm_source / ".git" / "agit" / "privacy-policy.json"
            destination.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(policy, destination)
        with (output / "identity-seed.stdout.log").open("w") as stdout, \
             (output / "identity-seed.stderr.log").open("w") as stderr:
            subprocess.run([str(binary), "__prepare-session-local-v1", str(warm_source), args.branch,
                            str(output / "identity-seed"), "--reference"], env=env,
                           stdout=stdout, stderr=stderr, timeout=21600, check=True)
        for database in privacy_home.rglob("*.sqlite"):
            with sqlite3.connect(database) as connection:
                checkpoint = connection.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchone()
                if checkpoint[0]:
                    raise SystemExit("Identity seed is still being written; cannot freeze measurement dependencies")
    samples = {"reference": [], "candidate": []}
    results = []
    for run in range(args.runs):
        pair = {}
        reference_first = (run % 2 == 0) != args.candidate_first
        order = ["reference", "candidate"] if reference_first else ["candidate", "reference"]
        for variant in order:
            destination = output / f"{variant}-{run + 1}"
            command = [str(binary), "__prepare-session-local-v1", str(source), args.branch, str(destination)]
            if variant == "reference":
                command.append("--reference")
            print(f"Starting {variant} run {run + 1}: complete history; no upload", flush=True)
            started = time.monotonic()
            with tempfile.TemporaryDirectory(prefix="agit-bench-home-") as private:
                isolated_home = Path(private) / "home"
                shutil.copytree(privacy_home, isolated_home)
                isolated_env = dict(env, AGIT_HOME=str(isolated_home))
                with (output / f"{variant}-{run + 1}.stdout.log").open("w") as stdout, \
                     (output / f"{variant}-{run + 1}.stderr.log").open("w") as stderr:
                    process = subprocess.run(command, env=isolated_env, stdout=stdout, stderr=stderr, timeout=21600)
            if process.returncode:
                raise SystemExit(f"{variant} failed with exit {process.returncode}; inspect {destination.name}.stderr.log. No speedup is claimed.")
            result = json.loads((destination / "result.json").read_text())
            assert result["uploaded"] is False
            if variant == "candidate" and "worker_fallback" in result["stages"]:
                raise SystemExit("Candidate required the reference fallback; no speedup is claimed")
            repository = result["published_repository"]
            heads = [head["oid"] for head in result["heads"]]
            git_env = dict(env, GIT_NO_LAZY_FETCH="1", GIT_ALLOW_PROTOCOL="file")
            objects = subprocess.run(
                ["git", "-C", repository, "rev-list", "--objects", "--no-object-names", *heads],
                env=git_env, check=True, capture_output=True).stdout
            checked = subprocess.run(
                ["git", "-C", repository, "cat-file", "--batch-check"],
                input=objects, env=git_env, check=True, capture_output=True).stdout
            if b" missing" in checked or len(checked.splitlines()) != len(objects.splitlines()):
                raise SystemExit("Reachable publication objects are incomplete; reject this candidate")
            subprocess.run(["git", "-C", repository, "fsck", "--strict", "--no-reflogs", *heads],
                           env=git_env, check=True, capture_output=True)
            result["reachable_objects_verified"] = len(objects.splitlines())
            samples[variant].append(result["preparation_seconds"])
            pair[variant] = result
            results.append({"run":run + 1, "variant":variant, "result":result})
            print(f"{variant}: preparation={result['preparation_seconds']:.3f}s; total={time.monotonic() - started:.3f}s; stages={result['stages']}", flush=True)
        for key in ["heads", "reports", "manifest", "snapshots"]:
            if pair["reference"][key] != pair["candidate"][key]:
                raise SystemExit(f"Complete publication differs in {key}; reject this candidate")
        print(f"Run {run + 1}: complete publication equality PASS", flush=True)
        medians = {key:statistics.median(value) for key, value in samples.items()}
        summary = {"samples":samples, "medians":medians,
                   "speedup":medians["reference"] / medians["candidate"],
                   "complete_publication_equal":True, "results":results}
        (output / "summary.json").write_text(json.dumps(summary, indent=2))
    print(json.dumps({"medians":medians,"speedup":summary["speedup"],"summary":str(output / "summary.json")}, indent=2))


if __name__ == "__main__":
    main()
