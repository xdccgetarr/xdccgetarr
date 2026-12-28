#!/usr/bin/env python3
"""
Runs the checks of the lab on a build, several at the same time.

    tools/lab/checks.py <xg build dir> [<check>...]

As root, or with sudo that asks for no password, each check has a network and processes of its own: many
use the same ports. Without that they run one after the other. The output of a check comes when it fails.
Left out are check-image.py, which needs Docker, and the long runs torture.py and soak.py.
"""

import os
import pathlib
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor, as_completed

LAB = pathlib.Path(__file__).resolve().parent
# the longest first
FIRST = ["check-upgrade.sh", "check-irc.py", "check-downloads.py", "check-writes.py", "check-jobs.py", "check-networks.py", "check.sh"]
LEFT_OUT = {"check-image.py"}
# most of the time a check waits; more at once would change what check-irc.py and check-downloads.py measure
AT_ONCE = 6
# in the namespaces: the loopback interface goes up, and the check runs as who started this
INSIDE = """
import fcntl, os, resource, socket, struct, sys
user, group, *command = sys.argv[1:]
fcntl.ioctl(socket.socket(socket.AF_INET, socket.SOCK_DGRAM), 0x8914, struct.pack("16sH14x", b"lo", 1))  # SIOCSIFFLAGS, IFF_UP
# sudo may leave 1024 open files, too few for the crowds of check-web.py
most = resource.getrlimit(resource.RLIMIT_NOFILE)[1]
try:
    resource.setrlimit(resource.RLIMIT_NOFILE, (65536, max(65536, most)))
except (OSError, ValueError):
    resource.setrlimit(resource.RLIMIT_NOFILE, (most, most))
if user != "0":
    os.setgroups(os.getgrouplist(os.environ["USER"], int(group)))
    os.setresgid(int(group), int(group), int(group))
    os.setresuid(int(user), int(user), int(user))
os.execvp(command[0], command)
"""


def alone():
    """What to start a check with, so that it has a network and processes of its own; None when that can't be."""
    space = ["unshare", "--net", "--pid", "--fork", "--kill-child", "--mount-proc"]
    if os.geteuid():
        space = ["sudo", "-n", "--preserve-env", "env", *("%s=%s" % (name, os.environ[name]) for name in ("PATH", "HOME", "USER") if name in os.environ), *space]
    space += [sys.executable, "-c", INSIDE, str(os.getuid()), str(os.getgid())]
    tried = subprocess.run([*space, "true"], capture_output=True, text=True)
    if tried.returncode:
        print("one after the other, no network for each: %s" % tried.stderr.strip())
    return None if tried.returncode else space


def main():
    build, *chosen = sys.argv[1:] or [None]
    if not build:
        raise SystemExit(__doc__)
    names = {path.name for path in LAB.glob("check*") if path.suffix in (".py", ".sh")} - LEFT_OUT - {pathlib.Path(__file__).name} | {"compare.py"}
    if unknown := set(chosen) - names:
        raise SystemExit("no such check: %s" % ", ".join(sorted(unknown)))
    names = sorted(chosen or names, key=lambda name: (FIRST.index(name) if name in FIRST else len(FIRST), name))
    space = alone()

    def run(name):
        began = time.monotonic()
        with tempfile.TemporaryFile("w+", errors="replace") as log:
            code = subprocess.run([*(space or []), LAB / name, os.path.abspath(build)], stdin=subprocess.DEVNULL, stdout=log, stderr=log).returncode
            log.seek(0)
            return name, code, time.monotonic() - began, log.read()

    failed = []
    with ThreadPoolExecutor(AT_ONCE if space else 1) as pool:
        for done in as_completed([pool.submit(run, name) for name in names]):
            name, code, seconds, text = done.result()
            if code:
                failed.append(name)
                print("--- %s\n%s" % (name, text))
            print("%s %s (%d s)" % ("FAIL" if code else "ok  ", name, seconds), flush=True)
    if failed:
        print("failed: %s" % ", ".join(failed))
    return bool(failed)


if __name__ == "__main__":
    sys.exit(main())
