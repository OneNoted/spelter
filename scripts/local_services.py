"""Interrupt private service checks without killing their cleanup handlers."""
import os
import signal
import subprocess
from contextlib import suppress


def handle_cancellation():
    def stop(signum, _frame):
        raise SystemExit(128 + signum)

    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGINT, stop)


def run_suite(command, *, cwd, env=None):
    # subprocess.run kills its direct child on cancellation. A service suite
    # needs time to stop any servers and delete its own cluster in finally.
    if os.name != "posix":
        return subprocess.run(command, cwd=cwd, env=env, check=True)
    with subprocess.Popen(command, cwd=cwd, env=env, start_new_session=True) as child:
        try:
            status = child.wait()
        except (KeyboardInterrupt, SystemExit):
            if child.poll() is None:
                with suppress(ProcessLookupError):
                    os.killpg(child.pid, signal.SIGTERM)
                try:
                    child.wait(timeout=150)
                except subprocess.TimeoutExpired:
                    with suppress(ProcessLookupError):
                        os.killpg(child.pid, signal.SIGKILL)
            raise
        if status:
            raise subprocess.CalledProcessError(status, command)
