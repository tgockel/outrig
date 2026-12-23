#!/usr/bin/env python3
"""Explicitly gated failure/cancellation matrix. Uses the same prerequisites as probe.py."""
import argparse
import json
import os
from pathlib import Path
import select
import signal
import subprocess
import sys
import time

from probe import STAGES, identity, require, run


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--run", action="store_true")
    parser.add_argument("--outrig", required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--stage", choices=STAGES)
    args = parser.parse_args()
    if not args.run:
        parser.error("explicit --run is required")
    require(not args.output.exists(), "output directory must not exist")
    args.output.mkdir(mode=0o700, parents=True)
    outcomes = []
    for stage in ((args.stage,) if args.stage else STAGES):
        for kind in ("failure", "SIGTERM", "SIGKILL"):
            output = args.output / f"{stage}-{kind}"
            mode = "owner" if stage == "owner-refused" else "other-kill"
            argv = [sys.executable, str(Path(__file__).with_name("probe.py")), "--run",
                    "--outrig", args.outrig, "--output", str(output), "--case", mode,
                    "--fail-after" if kind == "failure" else "--pause-after", stage]
            with (args.output / f"{stage}-{kind}.log").open("wb") as log:
                child = subprocess.Popen(argv, stdout=subprocess.PIPE, stderr=log, bufsize=0)
                creator_fd = None
                creator = None
                checked_creator = False
                try:
                    if kind != "failure":
                        deadline = time.monotonic() + 240
                        line = bytearray()
                        while True:
                            remaining = deadline - time.monotonic()
                            require(remaining > 0 and select.select([child.stdout], [], [], remaining)[0],
                                    f"stage {stage} never arrived")
                            byte = child.stdout.read(1)
                            require(byte, f"proof died before {stage}; see {log.name}")
                            line.extend(byte)
                            if byte == b"\n":
                                log.write(line)
                                heard = line.decode().strip()
                                if (stage == "session-spawned" and kind == "SIGKILL"
                                        and heard.startswith("session-creator: ")):
                                    pid = int(heard.split(": ")[1])
                                    creator_fd = os.pidfd_open(pid)
                                    creator = identity(pid)
                                if heard == f"{mode}: {stage}":
                                    if stage == "session-spawned" and kind == "SIGKILL":
                                        require(creator_fd is not None, "no spawned creator identity")
                                        journal = json.loads((output / "state.json").read_text())
                                        require(all(p["pid"] != creator["pid"]
                                            for c in journal["cases"] for p in c.get("processes", [])),
                                            "creator was already journaled: wrong fault window")
                                        # Keep this unrecorded creator alive through recovery, even
                                        # though its supervisor's death closes the authorization pipe.
                                        signal.pidfd_send_signal(creator_fd, signal.SIGSTOP)
                                        stop_deadline = time.monotonic() + 10
                                        while True:
                                            status = Path(f"/proc/{creator['pid']}/status").read_text()
                                            if any(row.startswith("State:") and "T" in row
                                                   for row in status.splitlines()):
                                                break
                                            require(time.monotonic() < stop_deadline, "creator did not stop")
                                            time.sleep(0.01)
                                    child.send_signal(getattr(signal, kind))
                                    break
                                line.clear()
                    stdout, _ = child.communicate(timeout=240)
                    log.write(stdout)
                    require(child.returncode != 0, "fault unexpectedly succeeded")
                    if kind == "SIGKILL":
                        recovered = subprocess.run([sys.executable, str(Path(__file__).with_name("probe.py")),
                            "--recover", str(output)], stdout=log, stderr=log, timeout=180)
                        require(recovered.returncode == 0, f"recovery failed: {output}")
                    report = json.loads((output / "state.json").read_text())
                    require(not report["cleanup_errors"] and all(c["clean"] for c in report["cases"]),
                            f"incomplete cleanup: {output}")
                    require(any(c["stage"] == stage for c in report["cases"]),
                            f"failed before target stage: {output}")
                    if creator_fd is not None:
                        require(not select.select([creator_fd], [], [], 0)[0],
                                "creator must remain alive across successful recovery")
                        signal.pidfd_send_signal(creator_fd, signal.SIGCONT)
                        require(select.select([creator_fd], [], [], 30)[0],
                                "unrecorded creator did not exit on pre-authorization EOF")
                        require(not (output / mode / "logs").exists(),
                                "delayed creator started a session after recovery")
                        require(not (output / f"{mode}-session.stderr").read_text(),
                                "creator failed instead of accepting pre-authorization EOF")
                        for case in report["cases"]:
                            for suffix in ("", "-mcp-reader"):
                                name = f"outrig-{case['session_id']}{suffix}"
                                require(run(["podman", "container", "exists", name], check=False).returncode == 1,
                                        f"late container after successful recovery: {name}")
                        checked_creator = True
                    outcome = {"stage": stage, "fault": kind, "clean": True}
                    if creator is not None:
                        outcome["unrecorded_creator_held_through_recovery"] = checked_creator
                    outcomes.append(outcome)
                    print(f"{stage}: {kind} cleaned", flush=True)
                finally:
                    if creator_fd is not None:
                        try:
                            signal.pidfd_send_signal(creator_fd, signal.SIGKILL)
                        except ProcessLookupError:
                            pass
                        require(select.select([creator_fd], [], [], 30)[0], "creator survived cleanup")
                        os.close(creator_fd)
                    if child.poll() is None:
                        child.send_signal(signal.SIGTERM)
                        try:
                            child.wait(timeout=60)
                        except subprocess.TimeoutExpired:
                            child.kill()
                            child.wait()
                            raise RuntimeError(f"recover retained journal at {output}")
                    if creator is not None and not checked_creator:
                        # A regression could have created consumers AFTER recovery marked the
                        # case clean. With the delayed creator dead, recheck those exact identities.
                        journal = json.loads((output / "state.json").read_text())
                        for case in journal["cases"]:
                            case["clean"] = False
                        (output / "state.json").write_text(json.dumps(journal) + "\n")
                        cleaned = subprocess.run([sys.executable, str(Path(__file__).with_name("probe.py")),
                            "--recover", str(output)], stdout=log, stderr=log, timeout=240)
                        require(cleaned.returncode == 0, f"recover retained journal at {output}")
    (args.output / "results.json").write_text(json.dumps(outcomes, indent=2) + "\n")


if __name__ == "__main__":
    main()
