#!/usr/bin/env python3
"""
Settings, folders, lock, start and stop of XG itself, not of xg-lab: what it writes to xg.config, what
it says, and how it ends.

    tools/lab/check-settings.py <build dir> [<other build dir>]

With another build, an older one, both take turns on the same folder, and only one of them runs on it.
Without one, the same build takes both parts.

settings/edited.config is a file changed by hand, settings/expected.config what XG makes of it.
--record writes that one again. It needs no network: the store has no servers.
"""

import base64
import contextlib
import hashlib
import os
import pathlib
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor

LAB = pathlib.Path(__file__).resolve().parent
EXPECTED = LAB / "settings/expected.config"
SECRET = "s3cret"
ROOT = os.geteuid() == 0
# the parts of XG whose lines are compared
LOGGERS = "App|Auth|CategoryFolders|CertificateValidation|JobFolders|PassiveDcc|Programm|SecurityEnvironment|SecuritySettings|Storage"
LINE = re.compile(r"(?m)^\d{4}-\d\d-\d\d \d\d:\d\d:\d\d ((?:INFO |WARN |ERROR|FATAL) (%s): .*)$" % LOGGERS)

HASHED = "INFO  Programm: Main() the web password of xg.config was in plain text or empty: it is a salted hash now"
WAITS = "FATAL Programm: XG waits 5 minutes before it exits, so that a restart does not loop; a stop ends the wait"
NO_FOLDERS = "INFO  CategoryFolders: FromSettings() no category folders: downloads go into the Download Folder"
MUSIC = "INFO  JobFolders: FromVariable() the finished file of a job of music goes into a folder of its own"
DONE = "INFO  App: OnShutdown() done: plugins stopped, the store written and closed"
USUAL = [NO_FOLDERS, MUSIC]


def stopped(name):
    return ["INFO  App: OnShutdown() triggered by " + name, DONE]


def same(what, found, expected):
    if found != expected:
        raise AssertionError("%s:\n  found    %s\n  expected %s" % (what, found, expected))


def mode(path):
    return oct(path.stat().st_mode & 0o777)


class Folder:
    """A home for XG, whose web server gets the port."""

    def __init__(self, name, port, config=None):
        self.home = WORK / name
        self.data = self.home / ".config/XG"
        self.config = self.data / "xg.config"
        self.port = port
        self.logs = 0
        self.data.mkdir(parents=True)
        if config is None:
            config = "<configuration><userSettings><XG.Config.Properties.Settings>%s</XG.Config.Properties.Settings></userSettings></configuration>" % (
                '<setting name="WebserverPort"><value>%d</value></setting>' % port)
        if config:
            self.config.write_text(config)
        self.give()

    def give(self):
        """To the user XG runs as, when this is root."""
        if ROOT:
            subprocess.run(["chown", "-R", "99:100", self.home], check=True)

    @contextlib.contextmanager
    def run(self, build, until, variables=None, as_root=False):
        """XG, once it wrote `until`; it is stopped at the end at the latest."""
        environment = {name: value for name, value in os.environ.items() if not name.upper().startswith(("XG_", "XDG_"))}
        environment.update({"HOME": str(self.home), "TZ": "UTC"}, **(variables or {}))
        command = ["./xg"]
        user = {"user": 99, "group": 100} if ROOT and not as_root else {}
        if as_root and not ROOT:
            # sudo may set XDG_CONFIG_HOME, from /etc/environment
            command = ["sudo", "-n", "env", "-u", "XDG_CONFIG_HOME", "HOME=%s" % self.home, *command]
        self.logs += 1
        log = WORK / ("%s.%d.log" % (self.home.name, self.logs))
        with open(log, "w") as output:
            process = subprocess.Popen(command, cwd=build, env=environment, stdout=output, stderr=output, umask=0o022, **user)
        process.text = log.read_text
        process.lines = lambda: [line[0] for line in sorted(LINE.findall(log.read_text()), key=lambda line: line[1])]
        try:
            end = time.monotonic() + 60
            while process.poll() is None and not re.search(until, log.read_text()):
                if time.monotonic() > end:
                    raise AssertionError("no '%s' after 60 seconds:\n%s" % (until, log.read_text()))
                time.sleep(0.05)
            yield process
        finally:
            if process.poll() is None:
                process.kill()
                process.wait()

    def start_and_stop(self, build, sent=signal.SIGTERM, variables=None, until="listening on"):
        with self.run(build, until, variables) as xg:
            xg.send_signal(sent)
            same("exit code of %s after %s" % (self.home.name, sent.name), xg.wait(30), 0)
            return xg

    def settings(self):
        text = self.config.read_text("utf-8-sig")
        return dict(re.findall(r'<setting name="(\w+)" serializeAs="String">\s*<value>\s*(.*?)\s*</value>', text, re.S))


def password_is(settings, password):
    digest = hashlib.pbkdf2_hmac("sha512", password.encode(), base64.b64decode(settings["PasswordSalt"]), 220000, 32)
    same("the hash of the password", settings["Password"], base64.b64encode(digest).decode())
    same("its iterations", settings["PasswordIterations"], "220000")


def expect_lines(xg, *expected):
    same("the log", xg.lines(), sorted((line for part in expected for line in part), key=lambda line: line.split()[1]))


def a_new_folder(xg, other):
    folder = Folder("new", 5556, "")
    folder.data.rmdir()
    folder.data.parent.rmdir()
    ran = folder.start_and_stop(xg)
    expect_lines(ran, [HASHED], USUAL, stopped("SIGTERM"))
    settings = folder.settings()
    same("the number of settings", len(settings), 50)
    same("the folders", (settings["TempPath"], settings["ReadyPath"]), ("%s/tmp/" % folder.data, "%s/dl/" % folder.data))
    password_is(settings, "xgisgreat")
    for name, right in {"": 0o755, "tmp": 0o755, "dl": 0o755, "xg.config": 0o600, "xg.lock": 0o644, "xgobjects.sqlite": 0o644}.items():
        same("the mode of '%s'" % name, mode(folder.data / name), oct(right))
    same("what is left of the last write", list(folder.data.glob("*.tmp")), [])


def turns(xg, other):
    """The other one reads and rewrites what this one wrote, and nothing changes."""
    folder = Folder("turns", 15571)
    # characters that XML can only have as a number, and an empty list
    folder.config.write_text(folder.config.read_text().replace(
        "<setting ", '<setting name="InstanceName"><value>a&#xFFFF;&#0;</value></setting>'
        '<setting name="CategoryFolders"><value></value></setting><setting ', 1))
    # a save closes one that is open to all
    folder.config.chmod(0o644)
    expect_lines(folder.start_and_stop(xg, signal.SIGINT), [HASHED], USUAL, stopped("SIGINT"))
    same("the mode after a save", mode(folder.config), "0o600")
    before = folder.config.read_bytes()
    assert b"<value>a&#xFFFF;&#x0;</value>" in before, before
    for build, sent in ((other, signal.SIGQUIT), (xg, signal.SIGTERM)):
        expect_lines(folder.start_and_stop(build, sent), USUAL, stopped(sent.name))
        same("xg.config after " + build.name, folder.config.read_bytes(), before)


def without_a_home(xg, other):
    """The folder is then below the home that /etc/passwd names; nobody has none there, and XG says so."""
    # nobody may not get into the folder of the build
    # and cp copies it: a process that another test starts now would keep the program open for writing, "Text file busy"
    subprocess.run(["cp", "-R", xg, WORK / "build"], check=True)
    xg = WORK / "build"
    for home in ([], ["HOME="]):
        ran = subprocess.run([*([] if ROOT else ["sudo", "-n"]), "env", "-u", "HOME", "-u", "XDG_CONFIG_HOME", *home,
                              "setpriv", "--reuid=65534", "--clear-groups", "./xg"],
                             cwd=xg, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=60)
        assert "'/nonexistent" in ran.stdout, ran.stdout


def one_at_a_time(xg, other):
    folder = Folder("lock", 15572)
    for first, second in ((xg, other), (other, xg)):
        with folder.run(first, "listening on") as running:
            before = folder.config.stat().st_mtime_ns
            with folder.run(second, "waits 5 minutes") as refused:
                refused.send_signal(signal.SIGTERM)
                same("exit code of the second XG", refused.wait(30), 1)
                expect_lines(refused, [
                    "FATAL Programm: Main() another XG is running on %s/ (it holds xg.lock): two of them would write over "
                    "each other's changes. Stop the other one first" % folder.data, WAITS])
            same("the time of xg.config", folder.config.stat().st_mtime_ns, before)
            running.send_signal(signal.SIGTERM)
            same("exit code of the first XG", running.wait(30), 0)


def edited(xg, other):
    """Comments, other settings, values that are wrong: kept, written as expected.config has them."""
    text = (LAB / "settings/edited.config").read_text()
    folder = Folder("edited", 15573, text.replace("{port}", "15573").replace("{folder}", str(WORK / "edited")))
    ran = folder.start_and_stop(xg)
    expect_lines(ran, [HASHED, "INFO  CategoryFolders: FromSettings() downloads of tv into /x", MUSIC], stopped("SIGTERM"), [
        "WARN  SecuritySettings: Migrate() the login was skipped for trusted networks; it is now required everywhere: set Allowed "
        "Hosts (Settings › General › Host), then choose Disabled for Local Addresses",
        "INFO  SecuritySettings: Migrate() TrustedNetworks '10.0.0.0/8' is dropped: the Trusted Networks now name the reverse "
        "proxies whose X-Forwarded-For XG believes, as in Sonarr",
        "INFO  SecuritySettings: Migrate() AllowedNetworks '10.0.0.0/8' is dropped: Sonarr has no Allowed Networks"])
    settings = folder.settings()
    password_is(settings, "pläin-" + SECRET)
    found = folder.config.read_bytes().decode()
    for value, mark in ((settings["Password"], "{hash}"), (settings["PasswordSalt"], "{salt}"), ("15573", "{port}"), (str(folder.home), "{folder}")):
        found = found.replace(value, mark)
    if RECORD:
        EXPECTED.write_bytes(found.encode())
    expected = EXPECTED.read_bytes().decode()
    same("xg.config", found.splitlines(), expected.splitlines())


def broken_files(xg, other):
    """The file stays, and nobody gets in with the default password: there is no web server."""
    start = b'<?xml version="1.0" encoding="utf-8"?>\n<configuration><userSettings>'
    setting = b'<XG.Config.Properties.Settings><setting name="Username"><value>joe</value></setting>'
    end = b"</XG.Config.Properties.Settings></userSettings></configuration>"
    named = lambda name, value: ('<setting name="%s"><value>%s</value></setting>' % (name, value)).encode()
    for name, text in (
            ("cut", start), ("cut-later", start + setting), ("refused", b"<configuration>]]></configuration>"), ("empty", b""), ("blank", b"\n"),
            ("utf-16", '<?xml version="1.0" encoding="utf-8"?><configuration/>'.encode("utf-16")), ("no-settings", start + b"</userSettings></configuration>"),
            ("not-utf-8", start + setting.replace(b"joe", b"jo\xe9")), ("forbidden", start), ("link", None),
            ("commented-out", start + setting + b'<setting name="Password"><!--<value>own</value>--></setting>'
             b"</XG.Config.Properties.Settings></userSettings></configuration>"),
            ("two-passwords", start + setting + named("Password", "") + named("Password", "own") + end),
            ("password-in-lower-case", start + setting + named("password", "own") + end),
            ("other-element", start + setting + b'<Setting name="Password"><value>own</value></Setting>' + end),
            ("other-attribute", start + setting + b'<setting Name="Password"><value>own</value></setting>' + end),
            ("salt-only", start + setting + named("PasswordSalt", "c2FsdA==") + end)):
        folder = Folder(name, 5556, "")
        if text is None:
            folder.config.symlink_to("away")
        else:
            folder.config.write_bytes(text)
            folder.config.chmod(0 if name == "forbidden" else 0o644)
        folder.give()
        with folder.run(xg, "without the web server") as ran:
            time.sleep(0.5)
            with socket.socket() as client:
                assert client.connect_ex(("127.0.0.1", 5556)) != 0, "the web server runs with the %s file" % name
            ran.send_signal(signal.SIGTERM)
            same("exit code with the %s file" % name, ran.wait(30), 0)
        assert "ERROR Programm: Main() can not read %s," % folder.config in ran.text(), ran.text()
        if text is None:
            same("the link", (os.readlink(folder.config), folder.config.exists()), ("away", False))
            continue
        same("the mode of the %s file" % name, mode(folder.config), "0o0" if name == "forbidden" else "0o600")
        folder.config.chmod(0o600)
        same("the %s file" % name, folder.config.read_bytes(), text)


def variables(xg, other):
    folder = Folder("variables", 15574)
    right = folder.start_and_stop(xg, variables={
        "XG__AUTH__METHOD": "basic", "XG__AUTH__REQUIRED": "disabledforlocalhost", "XG__AUTH__TRUSTCGNATIPADDRESSES": "TRUE",
        "XG__SERVER__TRUSTEDNETWORKS": "172.18.5.0/16;fd00::1", "XG__SERVER__ALLOWEDHOSTS": "XG.,[::1],*.Example.com,::ffff:192.0.2.4",
        "XG__AUTH__USERNAME": "Me", "XG__AUTH__RESETTOKEN": SECRET * 4, "XG__LOG__LEVEL": "Info",
        "XG_PASSIVE_DCC_PORTS": "50000-50001,50002:61234", "XG_PASSIVE_DCC_IP": "192.0.2.4",
        "XG_CATEGORY_FOLDERS": "tv,movies", "XG_JOB_FOLDER_CATEGORIES": "all"})
    expect_lines(right, [HASHED], stopped("SIGTERM"), [
        "INFO  PassiveDcc: Configure() passive DCC on ports 50000, 50001, 50002 (public 61234), public address 192.0.2.4",
        "INFO  CategoryFolders: FromVariable() downloads of tv, movies go into a folder per category",
        "INFO  JobFolders: FromVariable() the finished file of every job goes into a folder of its own",
        "INFO  SecurityEnvironment: Read() security settings from the environment: XG__AUTH__METHOD=Basic "
        "XG__AUTH__REQUIRED=DisabledForLocalhost XG__AUTH__TRUSTCGNATIPADDRESSES=true "
        "XG__SERVER__TRUSTEDNETWORKS=172.18.0.0/16,fd00::1/128 XG__SERVER__ALLOWEDHOSTS=xg,::1,*.example.com,192.0.2.4 "
        "XG__AUTH__USERNAME=me"])
    # none of them goes into the file
    settings = folder.settings()
    same("xg.config", [settings[name] for name in ("Username", "AuthenticationMethod", "PassiveDccPorts", "LogLevel")], ["xdccgetarr", "Forms", "", ""])

    wrong = folder.start_and_stop(xg, variables={
        "XG__AUTH__METHOD": "foo", "XG__AUTH__REQUIRED": "1", "XG__AUTH__TRUSTCGNATIPADDRESSES": "yes", "xg__auth__method": "Forms",
        "XG__SERVER__TRUSTEDNETWORKS": "10.0.0.0/8,0.0.0.0/0;x", "XG__SERVER__ALLOWEDHOSTS": "", "XG__AUTH__USERNAME": "a:b",
        "XG__AUTH__RESETTOKEN": SECRET, "XG__LOG__LEVEL": "loud",
        "XG_PASSIVE_DCC_PORTS": "1-x", "XG_PASSIVE_DCC_IP": "1.2.3", "XG_PASSIVE_DCC_IP_URL": "http://me:%s@example.com/" % SECRET,
        "XG_CATEGORY_FOLDERS": "tv,.x,TV", "XG_JOB_FOLDER_CATEGORIES": "false"})
    ignored = "ERROR SecurityEnvironment: Read() %s is ignored, xg.config's value stays: %s"
    expect_lines(wrong, stopped("SIGTERM"), [
        "ERROR Auth: Configured password reset token is shorter than 20 characters and will be ignored",
        "ERROR CategoryFolders: FromVariable() XG_CATEGORY_FOLDERS: the category '.x' must be a plain name of at most 64 letters, "
        "digits, spaces, '.', '_' or '-', not starting with '.'",
        "INFO  CategoryFolders: FromVariable() downloads of tv go into a folder per category",
        "INFO  JobFolders: FromVariable() no job folders: the finished files of every category go into its folder",
        "ERROR PassiveDcc: Load() XG_PASSIVE_DCC_PORTS is ignored: Invalid passive DCC port: x",
        "ERROR PassiveDcc: Load() XG_PASSIVE_DCC_IP is ignored: The public address must be an IPv4 address of four dotted numbers: 1.2.3",
        "ERROR PassiveDcc: Load() XG_PASSIVE_DCC_IP_URL is ignored: The address service must not hold a user name or password",
        "ERROR Programm: Main() XG__LOG__LEVEL 'loud' is not one of info, debug, trace: using the setting",
        ignored % ("XG__AUTH__METHOD", "'foo' is not Forms, Basic or External"),
        ignored % ("XG__AUTH__REQUIRED", "'1' is not Enabled, DisabledForLocalAddresses or DisabledForLocalhost"),
        ignored % ("XG__AUTH__TRUSTCGNATIPADDRESSES", "'yes' is not true or false"),
        ignored % ("XG__SERVER__TRUSTEDNETWORKS", "'x' is not a network like 172.18.0.0/16, fd00::/8 or a single address; "
                   "'0.0.0.0/0' is every address, not a reverse proxy: name the network your proxy is on"),
        ignored % ("XG__SERVER__ALLOWEDHOSTS", "it is empty: write * to allow any host"),
        ignored % ("XG__AUTH__USERNAME", "username must not contain ':'"),
        "WARN  SecurityEnvironment: Read() xg__auth__method is not read: the name is XG__AUTH__METHOD"])


def data_it_can_not_use(xg, other):
    for name, file, why in (
            ("broken", "xgobjects.sqlite", "XG can not open its data in {data}/ and stops: SQLite Error 26: 'file is not a database'."),
            ("db4o", "xgobjects.db4o", "xgobjects.db4o is the data of XG 3.3, which this version no longer reads: start XG 3.4.0.0 "
             "once on {data}/ to import it into xgobjects.sqlite, then this version again")):
        folder = Folder(name, 15575)
        (folder.data / file).write_text("this is no database, whatever its name says")
        folder.give()
        with folder.run(xg, "waits 5 minutes") as ran:
            ran.send_signal(signal.SIGTERM)
            same("exit code with the %s store" % name, ran.wait(30), 1)
            expect_lines(ran, [HASHED, WAITS, "FATAL Storage: Open() " + why.replace("{data}", str(folder.data))])
        same("what is in the store", (folder.data / file).read_text()[:7], "this is")


def not_as_root(xg, other):
    folder = Folder("root", 15576)
    before = folder.config.read_text("utf-8")
    with folder.run(xg, "Safety first", as_root=True) as ran:
        same("exit code as root", ran.wait(30), 255)
        expect_lines(ran, ["FATAL Programm: Sorry, you can't run XG with these permissions. Safety first!"])
    # it stops before it writes anything
    same("the files after a start as root", [file.name for file in folder.data.iterdir()], ["xg.config"])
    same("xg.config after a start as root", folder.config.read_text("utf-8"), before)


def folders_it_can_not_make(xg, other):
    folder = Folder("unwritable", 15577)
    folder.data.chmod(0o555)
    with folder.run(xg, "never") as ran:
        # as a shell and Docker say it: 134
        same("exit code", ran.wait(30), -signal.SIGABRT)
    folder.data.chmod(0o755)


def without_the_web_server(xg, other):
    folder = Folder("port", 15578)
    with socket.create_server(("", 15578)):
        ran = folder.start_and_stop(xg, until="FATAL")
        assert re.search("FATAL AWorker: StartRun.. XG.Plugin.Webserver.Plugin", ran.text()), ran.text()
        expect_lines(ran, [HASHED], USUAL, stopped("SIGTERM"))
    folder.config.write_text(re.sub(r'(name="UseWebserver" serializeAs="String">\s*<value>)True', r"\1False", folder.config.read_text("utf-8")))
    folder.give()
    with folder.run(xg, "") as ran:
        time.sleep(4)
        with socket.socket() as client:
            assert client.connect_ex(("127.0.0.1", 15578)) != 0, "the web server runs"
        ran.send_signal(signal.SIGTERM)
        same("exit code", ran.wait(30), 0)
        expect_lines(ran, stopped("SIGTERM"))


CHECKS = [a_new_folder, turns, without_a_home, one_at_a_time, edited, variables, data_it_can_not_use, not_as_root,
          folders_it_can_not_make, without_the_web_server]


def main():
    def result(check):
        try:
            check(*BUILDS)
        except Exception as error:
            return "FAIL %s: %s" % (check.__name__, error)
        return "ok   " + check.__name__.replace("_", " ")

    with ThreadPoolExecutor(4) as pool:
        results = list(pool.map(result, CHECKS))
    # they want the port of a_new_folder
    results.append(result(broken_files))
    results.append(result(no_secrets))
    print("\n".join(results))
    if any(line.startswith("FAIL") for line in results):
        print("the logs are in %s" % WORK)
        return 1
    # what XG wrote as root stays
    shutil.rmtree(WORK, ignore_errors=True)
    return 0


def no_secrets(xg, other):
    for log in WORK.glob("*.log"):
        assert SECRET not in log.read_text(), "%s has a secret" % log


if __name__ == "__main__":
    RECORD = "--record" in sys.argv
    BUILDS = [pathlib.Path(build).resolve() for build in sys.argv[1:] if build != "--record"]
    if len(BUILDS) not in (1, 2):
        raise SystemExit(__doc__)
    BUILDS = [BUILDS[0], BUILDS[-1]]
    WORK = pathlib.Path(tempfile.mkdtemp())
    WORK.chmod(0o755)
    sys.exit(main())
