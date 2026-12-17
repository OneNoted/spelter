"""Cancel a check with local stand-ins. No installed tools or cluster are used."""
import os
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

CHECK = Path(__file__).with_name("check").resolve()
STAND_IN = """
import json, os, signal, sys
from pathlib import Path

tool, *args = sys.argv
tool = Path(tool).name
root = Path(os.environ["TMPDIR"])
name = os.environ.get("SPELTER_TEST_CLUSTER", "").removeprefix("kind-")
if tool == "cargo" and args[0] == "metadata":
    print(json.dumps({"target_directory": str(root)}))
elif tool == "kind":
    if args[0] == "get":
        print("unrelated")
    else:
        assert args[args.index("--name") + 1] == name and name.startswith("spelter-check-")
        if args[0] == "create":
            (root / "owner").write_text(name)
        elif args[0] == "delete":
            assert (root / "owner").read_text() == name
            (root / "owner").unlink()
elif tool == "kubectl":
    if args[0] == "config":
        print("kind-" + name)
    elif args[0] == "wait":
        (root / "ready").touch()
        signal.alarm(10)
        signal.pause()
"""


def check_shutdown(interrupt):
    with tempfile.TemporaryDirectory(prefix="spelter-cancel-") as directory:
        root = Path(directory)
        tool = root / "tool"
        tool.write_text("#!" + sys.executable + "\n" + STAND_IN)
        tool.chmod(0o700)
        for name in ["kind", "kubectl", "helm", "skopeo", "lean", "openssl", "curl", "docker", "cargo"]:
            (root / name).symlink_to(tool)
        (root / "python3").symlink_to(sys.executable)
        with subprocess.Popen([sys.executable, CHECK, "kubernetes"], start_new_session=True,
                              env={"PATH": directory, "TMPDIR": directory, "PYTHONDONTWRITEBYTECODE": "1"}) as suite:
            deadline = time.monotonic() + 10
            while not (root / "ready").exists():
                assert suite.poll() is None and time.monotonic() < deadline, "suite did not start"
                time.sleep(0.01)
            if interrupt == signal.SIGINT:
                suite.send_signal(interrupt)
            else:
                os.killpg(suite.pid, interrupt)
            result = suite.wait(timeout=10)
        assert not (root / "owner").exists(), "interrupted check left its cluster behind"
        assert result == 128 + interrupt, result
        assert not list(root.glob("spelter-kube-check-*")), "temporary workspace left behind"


if __name__ == "__main__":
    check_shutdown(signal.SIGTERM)
    check_shutdown(signal.SIGINT)
    print("Both cancellation paths removed the private cluster and preserved the signal exit code.")
