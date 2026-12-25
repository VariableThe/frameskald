"""Private D-Bus + PipeWire, synthetic visual sources, no desktop or real consent bypass."""
import contextlib
import json
import os
import signal
import stat
from pathlib import Path
import shutil
import socket
import socketserver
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
        self.remotes = {}
        self.conn = Gio.bus_get_sync(Gio.BusType.SESSION)
        result = self.conn.call_sync(
            "org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus",
            "RequestName", variant("(su)", (NAME, 4)), None,
            Gio.DBusCallFlags.NONE, 1000, None,
        )
        assert result.unpack() == (1,), "fixture did not become the primary portal owner"
        owner = self.conn.call_sync(
            "org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus",
            "GetNameOwner", variant("(s)", (NAME,)), None,
            Gio.DBusCallFlags.NONE, 1000, None,
        )
        assert owner.unpack() == (self.conn.get_unique_name(),), "unexpected portal owner"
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
                assert self.mode in ("window", "revoked", "hidden", "delayed", "workspace_lost", "disappeared", "no_input", "session_lost", "source_ended") and args == (self.sessions[sender], {})
                # The connected descriptor addresses only the private test server.
                remote = socket.socket(socket.AF_UNIX)
                remote.connect(str(self.socket))
                self.remotes[sender] = remote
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


class ControlMock:
    request = b"[[BATCH]]j/clients;j/monitors"

    def __init__(self, runtime, cleanup):
        root = runtime/"hypr"/"frameskald-fixture"
        root.mkdir(parents=True, mode=0o700)
        self.path = root/".socket.sock"
        self.marker = None
        self.mode = "normal"

        class Handler(socketserver.BaseRequestHandler):
            def handle(self):
                self.request.settimeout(.25)
                data = b""
                while len(data) < len(ControlMock.request):
                    chunk = self.request.recv(128)
                    if not chunk:
                        return
                    data += chunk
                if data == ControlMock.request:
                    self.request.sendall(self.server.control.snapshot())

        self.server = socketserver.UnixStreamServer(str(self.path), Handler)
        self.server.control = self
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        cleanup.callback(self.server.server_close)
        cleanup.callback(self.server.shutdown)

    def snapshot(self):
        clients = []
        if self.marker and self.marker.is_file() and self.mode not in ("hidden", "disappeared"):
            try:
                pid = int(self.marker.read_text())
            except ValueError:
                # The test controller may still be writing its PID.
                pid = None
            if pid:
                clients.append({
                    "pid":pid,"address":"0x42","stableId":"synthetic-control","mapped":True,
                    "hidden":False,"visible":True,"acceptsInput":self.mode != "no_input",
                    "monitor":0,"size":[360,120],"workspace":{"id":1},"pinned":False,
                })
        monitors = [{
            "id":0,"disabled":False,"dpmsStatus":True,"specialWorkspace":{"id":0},
            "activeWorkspace":{"id":2 if self.mode == "workspace_lost" else 1},
        }]
        return (json.dumps(clients)+"\n"+json.dumps(monitors)).encode()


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


def run_cases(app, root, env, portal, control):
    call_seq = ["CreateSession", "SelectSources", "Start"]
    for mode in ("decline_local", "deny", "monitor", "missing", "hidden", "window", "revoked"):
        portal.mode = mode
        portal.calls.clear()
        portal.closures.clear()
        old_sessions = set(portal.sessions)
        state = str(root / ("case-" + mode))
        pid_file = root / ("control-" + mode)
        control.marker, control.mode = pid_file, ("hidden" if mode == "hidden" else "normal")
        var = {
            **env, "XDG_STATE_HOME":state, "FRAMESKALD_FIXTURE_CONSENT":mode,
            "FRAMESKALD_FIXTURE_CONTROL_PID":str(pid_file),
        }
        started = time.monotonic()
        r = subprocess.run([app, "window", "12" if mode == "revoked" else "2"], env=var, capture_output=True, text=True, timeout=16)
        elapsed = time.monotonic() - started
        files = list((Path(state) / "frameskald").glob("*"))
        assert not portal.errors, portal.errors
        if mode not in ("window", "revoked"):
            assert r.returncode != 0 and files == [], (mode, r.stdout, r.stderr, files)
            expected = [] if mode == "decline_local" else call_seq
            if mode == "hidden":
                expected = call_seq + ["OpenPipeWireRemote"]
                assert "did not become reachable" in r.stderr, r.stderr
            assert portal.calls == expected, (mode,portal.calls,r.stderr)
        else:
            assert r.returncode == 0 and len(files) == 1, (r.stdout, r.stderr, portal.calls, files)
            assert portal.calls == call_seq + ["OpenPipeWireRemote"], portal.calls
            (sender,) = set(portal.sessions) - old_sessions
            assert portal.closures == {sender}, "the app did not close this portal session"
            assert "Recording window" in r.stderr, r.stderr
            verify_pixels(files[0])
            if mode == "revoked":
                assert elapsed < 5, "the Closed signal did not stop the encoder"
        print(f"{mode}: PASS", flush=True)

    for mode in ("disappeared", "no_input", "workspace_lost", "session_lost", "source_ended"):
        portal.mode = mode
        portal.calls.clear()
        portal.closures.clear()
        old_sessions = set(portal.sessions)
        marker, encoder = root/("control-"+mode), root/("encoder-"+mode)
        ingress = root/("ingress-"+mode)
        control.marker, control.mode = marker, "normal"
        state = root/("case-"+mode)
        var = {
            **env,"XDG_STATE_HOME":str(state),"FRAMESKALD_FIXTURE_CONSENT":mode,
            "FRAMESKALD_FIXTURE_CONTROL_PID":str(marker),"FRAMESKALD_FIXTURE_ENCODER_PID":str(encoder),
            "FRAMESKALD_FIXTURE_INGRESS_PID":str(ingress),
        }
        child = subprocess.Popen([app, "window", "12"],env=var, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        retired = control.path.with_suffix(".retired")
        try:
            wait_for(lambda: encoder.is_file() and encoder.stat().st_size, "recording encoder")
            (sender,) = set(portal.remotes) - old_sessions
            time.sleep(1.15 if mode == "source_ended" else .4)
            began = time.monotonic()
            if mode == "session_lost":
                control.path.rename(retired)
            elif mode == "source_ended":
                # Terminate the isolated generated source, not FrameSkald or the portal.
                source_pid = int(ingress.read_text())
                assert source_pid > 1 and source_pid != child.pid
                os.kill(source_pid, signal.SIGTERM)
            else:
                control.mode = mode
            wait_for(lambda: portal.closures == {sender}, mode, seconds=.85)
            stopped_ms = (time.monotonic() - began) * 1000
            stdout, stderr = child.communicate(timeout=9)
            assert child.returncode==0 and b"Recording window" in stderr, (stdout, stderr)
            if mode == "source_ended":
                assert b"Saved partial clip:" in stdout and b"source ended before recording was stopped" in stderr, (stdout,stderr)
            else:
                assert b"Saved partial clip:" not in stdout, (stdout,stderr)
            (clip,) = list((state/"frameskald").glob("*"))
            verify_pixels(clip)
            print(f"{mode}: PASS (close requested within {stopped_ms:.0f} ms)", flush=True)
        finally:
            if retired.exists():
                retired.rename(control.path)
            if child.poll() is None:
                child.terminate()
                try:
                    child.communicate(timeout=9)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.communicate(timeout=3)

    # Keep the local WebM muxer frozen while testing the application's stop path.
    # A mock backend deliberately leaves the PipeWire connection open. The app
    # must close the portal and cut off the FD even while the muxer cannot handle EOF.
    portal.mode = "delayed"
    portal.calls.clear()
    portal.closures.clear()
    old_sessions = set(portal.sessions)
    pid_file = root/"muxer.pid"
    ingress_file = root/"ingress.pid"
    state = root/"case-delayed"
    env = {
        **env, "XDG_STATE_HOME":str(state), "FRAMESKALD_FIXTURE_CONSENT":"delayed",
        "FRAMESKALD_FIXTURE_CONTROL_PID":str(root/"delayed-control"),
        "FRAMESKALD_FIXTURE_ENCODER_PID":str(pid_file),
        "FRAMESKALD_FIXTURE_INGRESS_PID":str(ingress_file),
    }
    control.marker, control.mode = Path(env["FRAMESKALD_FIXTURE_CONTROL_PID"]), "normal"
    child = subprocess.Popen([app, "window", "15"],env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    encoder_pid = None
    try:
        wait_for(lambda: pid_file.is_file() and pid_file.stat().st_size, "encoder process")
        encoder_pid = int(pid_file.read_text())
        assert encoder_pid > 1
        wait_for(lambda: ingress_file.is_file() and ingress_file.stat().st_size, "source process")
        ingress_pid = int(ingress_file.read_text())
        assert ingress_pid > 1 and ingress_pid != encoder_pid
        # Allow enough red frames to populate the recording before freezing the muxer.
        time.sleep(1.15)
        (sender,) = set(portal.remotes) - old_sessions
        remote = portal.remotes[sender]
        os.kill(encoder_pid, signal.SIGSTOP)
        began = time.monotonic()
        child.terminate()
        def revoked():
            if portal.closures != {sender}:
                return False
            try:
                return remote.recv(1, socket.MSG_DONTWAIT | socket.MSG_PEEK) == b""
            except BlockingIOError:
                return False
        wait_for(revoked,"grant socket shutdown despite paused encoder",seconds=.75)
        assert child.poll() is None, "muxer already finalized instead of remaining delayed"
        wait_for(lambda: not Path(f"/proc/{ingress_pid}").exists(), "live source was not terminated", seconds=.75)
        print(f"frozen muxer grant revocation: PASS ({(time.monotonic()-began)*1000:.0f} ms)",flush=True)
    finally:
        if encoder_pid is not None:
            try:
                os.kill(encoder_pid,signal.SIGCONT)
            except ProcessLookupError:
                pass
        try:
            stdout, stderr = child.communicate(timeout=9)
        except subprocess.TimeoutExpired:
            child.kill()
            stdout, stderr = child.communicate(timeout=3)
        for remote in portal.remotes.values():
            remote.close()
    assert child.returncode == 0, (stdout, stderr)
    (clip,) = list((state/"frameskald").glob("*"))
    verify_pixels(clip)
    print("frozen muxer saved a valid clip on resume: PASS", flush=True)


def main():
    if len(sys.argv) == 2:
        app = str(Path(sys.argv[1]).resolve(strict=True))
        with tempfile.TemporaryDirectory(prefix="frameskald-bus-", dir="/tmp") as temp:
            root = Path(temp)
            config = root/"bus.conf"
            # No session activation directories or user bus exist in this bus.
            config.write_text(f"""<!DOCTYPE busconfig PUBLIC
                "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
                "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
                <busconfig><type>session</type><listen>unix:path={root/"bus"}</listen>
                <auth>EXTERNAL</auth><policy context="default"><allow send_destination="*"/>
                <allow receive_sender="*"/><allow own="*"/></policy></busconfig>""")
            env = dict(os.environ)
            for key in ("DBUS_SESSION_BUS_ADDRESS", "DBUS_SESSION_BUS_PID", "DBUS_STARTER_ADDRESS", "DBUS_STARTER_BUS_TYPE"):
                env.pop(key, None)
            subprocess.run(
                ["dbus-run-session","--config-file="+str(config),"--",sys.executable,__file__,
                 "--in-our-private-bus",str(root),app],
                env=env, timeout=70, check=True,
            )
        return
    assert len(sys.argv) == 4 and sys.argv[1] == "--in-our-private-bus"
    outer = Path(sys.argv[2]).resolve(strict=True)
    expected_address = "unix:path=" + str(outer/"bus")
    actual_address = os.environ.get("DBUS_SESSION_BUS_ADDRESS","").split(",",1)[0]
    meta = outer.stat()
    assert outer.parent == Path("/tmp") and outer.name.startswith("frameskald-bus-")
    assert meta.st_uid == os.getuid() and stat.S_IMODE(meta.st_mode) == 0o700
    assert actual_address == expected_address and (outer/"bus").is_socket()
    app = str(Path(sys.argv[3]).resolve(strict=True))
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
            "  --progress) printf '%s' \"$$\" > \"$FRAMESKALD_FIXTURE_CONTROL_PID\"; exec cat >/dev/null ;;\n"
            "  *) exit 2 ;;\n"
            "esac\n",
        )
        zenity.chmod(0o700)
        gst = bin_dir/"gst-launch-1.0"
        real_gst = shutil.which("gst-launch-1.0")
        assert real_gst is not None
        gst.write_text(
            "#!/bin/sh\n"
            "case \" $* \" in\n"
            "  *' fdsrc '*) if [ -n \"$FRAMESKALD_FIXTURE_ENCODER_PID\" ]; then printf '%s' \"$$\" > \"$FRAMESKALD_FIXTURE_ENCODER_PID\"; fi ;;\n"
            "  *' pipewiresrc '*) if [ -n \"$FRAMESKALD_FIXTURE_INGRESS_PID\" ]; then printf '%s' \"$$\" > \"$FRAMESKALD_FIXTURE_INGRESS_PID\"; fi ;;\n"
            "esac\n"
            f"exec {real_gst} \"$@\"\n",
        )
        gst.chmod(0o700)
        env = {
            **os.environ, "XDG_RUNTIME_DIR":temp, "PIPEWIRE_RUNTIME_DIR":temp,
            "PIPEWIRE_CONFIG_DIR":str(config), "PIPEWIRE_REMOTE":"pipewire-0",
            "XDG_STATE_HOME":str(root/"state"), "XDG_CACHE_HOME":str(root/"cache"),
            "XDG_CONFIG_HOME":str(root/"config"), "GIO_USE_VFS":"local",
            "WAYLAND_DISPLAY":"nonexistent-frameskald-fixture",
            "HYPRLAND_INSTANCE_SIGNATURE":"frameskald-fixture",
            "PATH":str(bin_dir)+":"+os.environ["PATH"],
        }
        env.pop("DISPLAY",None)
        env.pop("PULSE_SERVER",None)
        env.pop("FRAMESKALD_FIXTURE_ENCODER_PID",None)
        env.pop("FRAMESKALD_FIXTURE_INGRESS_PID",None)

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
        control = ControlMock(root, cleanup)
        loop = GLib.MainLoop()
        outcome = []
        def cases():
            try:
                run_cases(app, root, env, portal, control)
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
