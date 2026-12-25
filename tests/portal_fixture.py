"""Private D-Bus + PipeWire, synthetic visual sources, no desktop or real consent bypass."""
import contextlib
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time

from gi.repository import Gio, GLib

NAME = "org.freedesktop.portal.Desktop"
ROOT = "/org/freedesktop/portal/desktop"
SCREENCAST = "org.freedesktop.portal.ScreenCast"
SESSION = "org.freedesktop.portal.Session"
REQUEST = "org.freedesktop.portal.Request"
portal_xml = """
<node><interface name="org.freedesktop.portal.ScreenCast">
  <property name="AvailableSourceTypes" type="u" access="read"/>
  <property name="AvailableCursorModes" type="u" access="read"/>
  <method name="CreateSession"><arg type="a{sv}" direction="in"/><arg type="o" direction="out"/></method>
  <method name="SelectSources"><arg type="o" direction="in"/><arg type="a{sv}" direction="in"/><arg type="o" direction="out"/></method>
  <method name="Start"><arg type="o" direction="in"/><arg type="s" direction="in"/><arg type="a{sv}" direction="in"/><arg type="o" direction="out"/></method>
  <method name="OpenPipeWireRemote"><arg type="o" direction="in"/><arg type="a{sv}" direction="in"/><arg type="h" direction="out"/></method>
</interface></node>
"""
session_xml = """
<node><interface name="org.freedesktop.portal.Session">
  <method name="Close"/>
</interface></node>
"""


def variant(signature, value):
    return GLib.Variant(signature, value)


class Portal:
    def __init__(self, env, runtime_socket, red):
        self.env = env
        self.socket = runtime_socket
        self.red = red
        self.mode = "deny"
        self.calls = []
        self.errors = []
        self.closures = set()
        self.sessions = {}
        self.conn = Gio.bus_get_sync(Gio.BusType.SESSION)
        self.conn.call_sync(
            "org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus",
            "RequestName", variant("(su)", (NAME, 4)), None,
            Gio.DBusCallFlags.NONE, 1000, None,
        )
        spec = Gio.DBusNodeInfo.new_for_xml(portal_xml).interfaces[0]
        self.session_spec = Gio.DBusNodeInfo.new_for_xml(session_xml).interfaces[0]
        self.conn.register_object(ROOT, spec, self.call, self.property, None)

    @staticmethod
    def property(_conn, _sender, _path, _interface, name):
        return variant("u", 7 if name == "AvailableSourceTypes" else 3)

    def close(self, _conn, sender, path, _interface, method, _parameters, reply):
        assert sender in self.sessions and path == self.sessions[sender]
        assert method == "Close"
        self.closures.add(sender)
        reply.return_value(None)

    def call(self, conn, sender, _path, _interface, method, parameters, reply):
        self.calls.append(method)
        try:
            args = parameters.unpack()
            options = args[-1]
            result, code = {}, 0
            if method != "OpenPipeWireRemote":
                who = sender.lstrip(":").replace(".", "_")
                request = f"{ROOT}/request/{who}/{options['handle_token']}"
            if method == "CreateSession":
                assert set(options) == {"handle_token", "session_handle_token"}
                path = f"{ROOT}/session/{who}/{options['session_handle_token']}"
                self.sessions[sender] = path
                conn.register_object(path, self.session_spec, self.close, None, None)
                # This property is a string in the actual portal protocol.
                result["session_handle"] = variant("s", path)
            elif method == "SelectSources":
                assert args[0] == self.sessions[sender]
                assert {k: v for k, v in options.items() if k != "handle_token"} == {
                    "types": 2, "multiple": False, "cursor_mode": 1, "persist_mode": 0,
                }
            elif method == "Start":
                assert args[:2] == (self.sessions[sender], "")
                if self.mode == "deny":
                    code = 1
                else:
                    node, serial = self.red
                    properties = {"pipewire-serial": variant("t", serial)}
                    if self.mode != "missing":
                        properties["source_type"] = variant("u", 1 if self.mode == "monitor" else 2)
                    result["streams"] = variant("a(ua{sv})", [(node, properties)])
            elif method == "OpenPipeWireRemote":
                assert self.mode in ("window", "revoked") and args == (self.sessions[sender], {})
                # The connected descriptor addresses only the private test server.
                with socket.socket(socket.AF_UNIX) as remote:
                    remote.connect(str(self.socket))
                    fds = Gio.UnixFDList.new()
                    handle = fds.append(remote.fileno())
                    reply.return_value_with_unix_fd_list(variant("(h)", (handle,)), fds)
                if self.mode == "revoked":
                    def revoke():
                        conn.emit_signal(sender, self.sessions[sender], SESSION, "Closed", variant("(a{sv})", ({},)))
                        return False
                    GLib.timeout_add(1100, revoke)
                return
            else:
                raise AssertionError(method)
            reply.return_value(variant("(o)", (request,)))
            conn.emit_signal(sender, request, REQUEST, "Response", variant("(ua{sv})", (code, result)))
        except Exception as error:
            self.errors.append(error)
            reply.return_dbus_error("org.freedesktop.portal.Error.Failed", "Mock portal assertion failed")


def wait_for(test, label, seconds=6):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        result = test()
        if result:
            return result
        time.sleep(0.025)
    raise AssertionError(f"Timed out: {label}")


def verify_pixels(filename):
    probe = subprocess.check_output(
        ["ffprobe","-v","error","-show_streams","-of","json",filename], text=True, timeout=6
    )
    (stream,) = json.loads(probe)["streams"]
    assert (stream["codec_type"], stream["width"], stream["height"]) == ("video", 320, 180)
    pixel = subprocess.check_output([
        "ffmpeg","-v","error","-i",filename,"-vframes","1","-vf","scale=1:1","-pix_fmt","rgb24","-f","rawvideo","-",
    ], timeout=6)
    assert len(pixel) == 3 and pixel[0] > 170 and pixel[1] < 70 and pixel[2] < 70, pixel


def run_cases(app, root, env, portal):
    call_seq = ["CreateSession", "SelectSources", "Start"]
    for mode in ("decline_local", "deny", "monitor", "missing", "window", "revoked"):
        portal.mode = mode
        portal.calls.clear()
        state = str(root / ("case-" + mode))
        var = {**env, "XDG_STATE_HOME":state, "FRAMESKALD_FIXTURE_CONSENT":mode}
        started = time.monotonic()
        r = subprocess.run([app, "window", "12" if mode == "revoked" else "2"], env=var, capture_output=True, text=True, timeout=16)
        elapsed = time.monotonic() - started
        files = list((Path(state) / "frameskald").glob("*"))
        assert not portal.errors, portal.errors
        if mode not in ("window", "revoked"):
            assert r.returncode != 0 and files == [], (mode, r.stdout, r.stderr, files)
            assert portal.calls == ([] if mode == "decline_local" else call_seq), (mode,portal.calls,r.stderr)
        else:
            assert r.returncode == 0 and len(files) == 1, (r.stdout, r.stderr, portal.calls, files)
            assert portal.calls == call_seq + ["OpenPipeWireRemote"], portal.calls
            assert portal.closures, "the app did not close the successful portal session"
            assert "Recording window" in r.stderr, r.stderr
            verify_pixels(files[0])
            if mode == "revoked":
                assert elapsed < 5, "the Closed signal did not stop the encoder"
        print(f"{mode}: PASS")


def main():
    app = str(Path(sys.argv[1]).resolve(strict=True))
    # A caller must create a private D-Bus session with dbus-run-session.
    assert os.getenv("FRAMESKALD_PRIVATE_TEST") == "1"
    with tempfile.TemporaryDirectory(prefix="frameskald-fixture-") as temp, contextlib.ExitStack() as cleanup:
        root = Path(temp)
        config = root / "pw-config"
        config.mkdir()
        for basename in ("pipewire.conf","client.conf"):
            shutil.copyfile(Path("/usr/share/pipewire") / basename, config / basename)
        bin_dir = root / "tools"
        bin_dir.mkdir()
        zenity = bin_dir / "zenity"
        zenity.write_text(
            "#!/bin/sh\n"
            "case $1 in\n"
            "  --question) [ \"$FRAMESKALD_FIXTURE_CONSENT\" != 'decline_local' ] ;;\n"
            "  --progress) cat >/dev/null ;;\n"
            "  *) exit 2 ;;\n"
            "esac\n",
            encoding="utf-8",
        )
        zenity.chmod(0o700)
        env = {
            **os.environ, "XDG_RUNTIME_DIR":temp, "PIPEWIRE_RUNTIME_DIR":temp,
            "PIPEWIRE_CONFIG_DIR":str(config), "PIPEWIRE_REMOTE":"pipewire-0",
            "XDG_STATE_HOME":str(root/"state"), "XDG_CACHE_HOME":str(root/"cache"),
            "XDG_CONFIG_HOME":str(root/"config"), "GIO_USE_VFS":"local",
            "WAYLAND_DISPLAY":"nonexistent-frameskald-fixture", "PATH":str(bin_dir)+":"+os.environ["PATH"],
        }
        env.pop("DISPLAY",None)
        env.pop("PULSE_SERVER",None)

        def process(*argv):
            log = cleanup.enter_context((root / f"{argv[0]}-{time.monotonic_ns()}.log").open("w+"))
            child = subprocess.Popen(argv,env=env,stdout=log,stderr=log)
            def stop():
                if child.poll() is None:
                    child.terminate()
                    try:
                        child.wait(3)
                    except subprocess.TimeoutExpired:
                        child.kill()
                        child.wait(3)
            cleanup.callback(stop)
            return child

        process("pipewire")
        pw_socket = root/"pipewire-0"
        wait_for(pw_socket.is_socket, "private PipeWire socket")
        process("wireplumber","-p","policy")
        for color, dims in [("red",(320,180)), ("green",(176,144))]:
            process(
                "gst-launch-1.0","-q","videotestsrc","is-live=true",f"pattern={color}","!",
                f"video/x-raw,format=I420,width={dims[0]},height={dims[1]},framerate=25/1","!",
                "pipewiresink","mode=provide",
                f"stream-properties=props,media.class=(string)Video/Source,node.name=(string)fixture-{color}",
            )

        def nodes():
            objects = json.loads(subprocess.check_output(["pw-dump"],env=env,timeout=4))
            found = {}
            for obj in objects:
                props = obj.get("info",{}).get("props",{})
                name=props.get("node.name","")
                if name in ("fixture-red","fixture-green"):
                    found[name] = (obj["id"], props["object.serial"])
            return found if len(found) == 2 else None

        red = wait_for(nodes,"synthetic red and green video sources")["fixture-red"]
        portal = Portal(env, pw_socket, red)
        loop = GLib.MainLoop()
        outcome = []
        def cases():
            try:
                run_cases(app, root, env, portal)
            except Exception as error:
                outcome.append(error)
            finally:
                GLib.idle_add(loop.quit)
        t = threading.Thread(target=cases)
        t.start()
        loop.run()
        t.join()
        if outcome:
            raise outcome[0]


if __name__ == "__main__":
    main()
