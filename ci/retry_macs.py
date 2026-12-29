#!/usr/bin/env python3
"""Starts a workflow run's macOS jobs again when GitHub had no Mac for them.

    ci/retry_macs.py <run id>             (needs GITHUB_TOKEN, actions: write)
    ci/retry_macs.py --check <run id>     says what it would do, does nothing

GitHub gives a job up when no machine takes it within 15 minutes, which
happens to macOS jobs at busy hours. Only that is tried again: a run in which
anything else failed is left alone, as is one whose branch has moved on.
"""

import json
import os
import sys
import time
import urllib.error
import urllib.request

REPO = os.environ.get("GITHUB_REPOSITORY", "hyarthi/flwrs")
NOT_ACQUIRED = "not acquired by Runner"
PAUSE = 20 * 60  # between tries, besides the 15 minutes a job waits
GIVE_UP = 5.5 * 3600  # a job's own limit is 6 hours
ATTEMPTS = 20


def api(path, method="GET"):
    request = urllib.request.Request(f"https://api.github.com/repos/{REPO}{path}", method=method)
    request.add_header("Accept", "application/vnd.github+json")
    if token := os.environ.get("GITHUB_TOKEN"):
        request.add_header("Authorization", f"Bearer {token}")
    for wait in (5, 30, 120, None):
        try:
            with urllib.request.urlopen(request, timeout=30) as r:
                text = r.read()
            return json.loads(text) if text.strip() else None
        except (OSError, urllib.error.HTTPError) as e:
            refused = isinstance(e, urllib.error.HTTPError) and e.code < 500 and e.code != 429
            if wait is None or refused:
                raise
            time.sleep(wait)


def jobs_of(run_id):
    found, page = [], 1
    while True:
        jobs = api(f"/actions/runs/{run_id}/jobs?per_page=100&page={page}")["jobs"]
        found += jobs
        if len(jobs) < 100:
            return found
        page += 1


def is_mac(job):
    return any(label.startswith("macos") for label in job["labels"])


def never_started(job):
    """Given up for want of a machine, not cancelled by someone or a newer push."""
    if job["conclusion"] != "cancelled" or job["runner_name"]:
        return False
    return any(NOT_ACQUIRED in (a["message"] or "") for a in api(f"/check-runs/{job['id']}/annotations"))


def why_not(run):
    """Why this run isn't to be started again, or None."""
    if run["status"] != "completed":
        return "it's still running"
    if run["conclusion"] == "success":
        return "it succeeded"
    if run["event"] == "pull_request":
        return "pull requests run nothing on macOS"
    if run["run_attempt"] >= ATTEMPTS:
        return f"it was tried {run['run_attempt']} times"
    branch = run["head_branch"]
    tag = run["event"] == "push" and not on_branch(branch)
    if run["name"] == "Release" and not tag:
        return "a rehearsal does without macOS"
    if not tag and on_branch(branch) != run["head_sha"]:
        return f"{branch} has moved on"
    # What says the others' results fails with them.
    bad = [
        j for j in jobs_of(run["id"])
        if j["conclusion"] not in ("success", "skipped") and not j["name"].endswith("All tests")
    ]
    others = [j["name"] for j in bad if not (is_mac(j) and never_started(j))]
    if others:
        return f"other jobs failed or were cancelled: {', '.join(others)}"
    if not bad:
        return "no macOS job went without a machine"
    return None


def on_branch(name):
    """The branch's newest commit, None when there's no such branch."""
    try:
        return api(f"/branches/{name}")["commit"]["sha"]
    except urllib.error.HTTPError as e:
        if e.code == 404:
            return None
        raise


def got_machines(run_id):
    """Waits until each macOS job has a machine (True) or was given up."""
    while True:
        time.sleep(60)
        macs = [j for j in jobs_of(run_id) if is_mac(j)]
        if macs and all(j["runner_name"] for j in macs):
            return True
        if api(f"/actions/runs/{run_id}")["status"] == "completed":
            return False


def main():
    check = sys.argv[1] == "--check"
    run_id = sys.argv[-1]
    until = time.monotonic() + GIVE_UP
    while True:
        run = api(f"/actions/runs/{run_id}")
        if reason := why_not(run):
            print(f"run {run_id} isn't started again: {reason}", flush=True)
            return
        if check:
            print(f"run {run_id}: its macOS jobs would be started again")
            return
        # A try takes the pause and up to about half an hour.
        if time.monotonic() + PAUSE + 1800 > until:
            print("::warning::no Mac for hours; start the failed jobs again by hand later", flush=True)
            return
        time.sleep(PAUSE)
        # Someone may have started it again, or pushed, meanwhile.
        if why_not(api(f"/actions/runs/{run_id}")):
            continue
        print(f"attempt {run['run_attempt'] + 1} of run {run_id}", flush=True)
        api(f"/actions/runs/{run_id}/rerun-failed-jobs", "POST")
        if got_machines(run_id):
            print("every macOS job has a machine", flush=True)
            return


if __name__ == "__main__":
    main()
