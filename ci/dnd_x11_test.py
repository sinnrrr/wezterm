"""Drag a file from a GTK window onto a real wezterm-gui window on the current X display.
Usage: dnd_x11_test.py WEZTERM_GUI KITTEN OUTPUT_DIR
Needs an X server started with -noreset, xdotool, openbox, x11-utils, imagemagick, python3-gi and gir1.2-gtk-3.0."""

import os
import re
import shlex
import subprocess
import sys
import time
import traceback
from pathlib import Path

CONFIG = """
local config = wezterm.config_builder()
config.front_end = "Software"
config.enable_wayland = false
config.check_for_updates = false
config.enable_tab_bar = false
config.initial_cols = 60
config.initial_rows = 20
return config
"""

SOURCE = """
import sys
import gi
gi.require_version("Gtk", "3.0")
gi.require_version("Gdk", "3.0")
from gi.repository import Gdk, GLib, Gtk

def log(*words):
    print(*words, flush=True)

state = {}

def begin(widget, context):
    log("drag-begin")
    state.update(accepted=False, timer=GLib.timeout_add(5, poll, context))

def poll(context):
    accepted = int(context.get_selected_action()) != 0
    if accepted != state["accepted"]:
        state["accepted"] = accepted
        log("accepted" if accepted else "not-accepted")
    return True

def get(widget, context, data, info, when):
    log("drag-data-get", data.get_target().name())
    data.set_uris([GLib.filename_to_uri(sys.argv[1])])

def failed(widget, context, result):
    log("drag-failed", result)
    return False

def end(widget, context):
    GLib.source_remove(state["timer"])
    log("drag-end", "succeeded" if Gdk.drag_drop_succeeded(context) else "refused")

GLib.set_prgname("dnd-source")
window = Gtk.Window(title="dnd-source")
window.set_default_size(200, 200)
box = Gtk.EventBox()
box.add(Gtk.Label(label="drag me"))
box.drag_source_set(Gdk.ModifierType.BUTTON1_MASK, [], Gdk.DragAction.COPY)
box.drag_source_add_uri_targets()
box.connect("drag-begin", begin)
box.connect("drag-data-get", get)
box.connect("drag-failed", failed)
box.connect("drag-end", end)
window.add(box)
window.connect("destroy", Gtk.main_quit)
window.show_all()
Gtk.main()
"""

READER = """
import os, sys, tty
tty.setraw(0)
out = os.open(sys.argv[1], os.O_CREAT | os.O_WRONLY | os.O_TRUNC)
while data := os.read(0, 4096):
    os.write(out, data)
"""


def run(*args):
    return subprocess.run(args, capture_output=True, text=True, timeout=30, check=False)


def xdotool(*args):
    result = run("xdotool", *map(str, args))
    if result.returncode != 0:
        raise RuntimeError(f"xdotool {args}: {result.stderr}")
    return result.stdout


def wait_for(what, probe, timeout=30):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if value := probe():
            return value
        time.sleep(0.05)
    raise TimeoutError(f"timed out after {timeout}s waiting for {what}")


def read(path):
    return path.read_bytes() if path.exists() else b""


class Scenario:
    def __init__(self, gui, out, name):
        self.gui, self.name, self.out = gui, name, out / name
        self.out.mkdir(parents=True)
        self.source_log = self.out / "source.log"
        self.procs = []

    def spawn(self, args, log, **env):
        with open(log, "wb") as stream:
            proc = subprocess.Popen(
                args,
                stdin=subprocess.DEVNULL,
                stdout=stream,
                stderr=stream,
                env={**os.environ, "GDK_BACKEND": "x11", "NO_AT_BRIDGE": "1", **env},
            )
        self.procs.append(proc)
        return proc

    def start_gui(self, prog):
        config = self.out / "wezterm.lua"
        config.write_text('local wezterm = require "wezterm"' + CONFIG)
        args = [self.gui, "--config-file", config, "start", "--always-new-process"]
        args += ["--class", f"dnd-{self.name}", "--", *prog]
        return self.spawn(
            args,
            self.out / "wezterm.log",
            WEZTERM_LOG="info,window::os::x11::window=trace",
        )

    def place(self, window_class, x, y):
        def find():
            found = run("xdotool", "search", "--onlyvisible", "--classname", f"^{window_class}$")
            return found.stdout.split()

        window = wait_for(f"window {window_class}", find, 60)[-1]
        xdotool("windowmove", window, x, y)
        last = {}

        def settled():
            nonlocal last
            shell = xdotool("getwindowgeometry", "--shell", window)
            previous, last = last, dict(re.findall(r"(\w+)=(\d+)", shell))
            near = abs(int(last["X"]) - x) < 50 and abs(int(last["Y"]) - y) < 50
            return previous == last and near

        wait_for(f"{window_class} to settle at {x},{y}", settled)
        return tuple(int(last[k]) for k in ("X", "Y", "WIDTH", "HEIGHT"))

    def drag(self, path, answered=lambda: True):
        self.spawn([sys.executable, "-c", SOURCE, path], self.source_log)
        sx, sy, sw, sh = self.place("dnd-source", 40, 200)
        tx, ty, tw, th = self.place(f"dnd-{self.name}", 500, 100)
        x0, y0, x1, y1 = sx + sw // 2, sy + sh // 2, tx + tw // 2, ty + th // 2
        print(f"drag {x0},{y0} -> {x1},{y1} (target {tw}x{th})")
        xdotool("mousemove", x0, y0)
        xdotool("mousedown", 1)
        try:
            for step in range(1, 5):
                xdotool("mousemove", x0 + step * 8, y0)
            wait_for("the GTK drag to begin", lambda: b"drag-begin" in read(self.source_log))
            for step in range(1, 41):
                x, y = x0 + (x1 - x0) * step // 40, y0 + (y1 - y0) * step // 40
                xdotool("mousemove", x, y)
                time.sleep(0.01)
            wiggle, steady_since = 0, None

            def accepted():
                nonlocal wiggle, steady_since
                wiggle ^= 3
                xdotool("mousemove", x1 + wiggle, y1)
                if not answered() or read(self.source_log).splitlines()[-1] != b"accepted":
                    steady_since = None
                    return False
                steady_since = steady_since or time.monotonic()
                return time.monotonic() - steady_since > 0.5

            wait_for("wezterm to accept the drag", accepted)
            self.screenshot("before-release")
        finally:
            xdotool("mouseup", 1)

    def check_source(self):
        wait_for("the source to see XdndFinished", lambda: b"drag-end" in read(self.source_log))
        log = read(self.source_log)
        assert b"drag-failed" not in log, log
        assert b"drag-data-get text/uri-list" in log, log
        return log

    def screenshot(self, name):
        run("import", "-window", "root", str(self.out / f"{name}.png"))

    def diagnose(self):
        self.screenshot("failure")
        tree = run("xwininfo", "-root", "-tree").stdout
        report = [tree]
        for window in re.findall(r"^\s+(0x[0-9a-f]+) .*dnd-", tree, re.MULTILINE):
            report += [f"== {window}", run("xprop", "-id", window).stdout]
        (self.out / "windows.txt").write_text("\n".join(report))
        for log in sorted(self.out.glob("*.log")):
            lines = read(log).decode(errors="replace").splitlines()
            lines = [line for line in lines if "PropertyNotifyEvent" not in line]
            print(f"--- {log}", *lines[-80:], sep="\n")

    def stop(self):
        for proc in self.procs:
            proc.kill()
            proc.wait()


def protocol_drop(scenario, kitten):
    source = scenario.out / "plain.bin"
    source.write_bytes(os.urandom(5000))
    dest = scenario.out / "dest"
    dest.mkdir()
    tty, status = scenario.out / "tty.log", scenario.out / "status"
    command = [kitten, "dnd", "--drop-anywhere", "copy", "--drop-dest", str(dest)]
    command += ["--exit-on", "drop-finish"]
    inner = ["script", "-qefc", shlex.join(command), str(tty)]
    gui = scenario.start_gui(
        ["sh", "-c", f"{shlex.join(inner)}; echo $? > {shlex.quote(str(status))}"]
    )
    wait_for(
        "kitten to register for drops",
        lambda: re.search(rb"\x1b\]72;t=a[^\x1b]*\x1b\\", read(tty)),
        60,
    )
    scenario.drag(source, lambda: b"\x1b]72;t=m:o=1" in read(tty))
    scenario.check_source()
    code = gui.wait(30)
    assert code == 0, f"wezterm-gui exited with {code}"
    assert read(status) == b"0\n", f"kitten exit status {read(status)!r}"
    names = [p.name for p in dest.iterdir()]
    assert names == [source.name], names
    assert read(dest / source.name) == read(source), "content differs"


def legacy_paste(scenario, _kitten):
    source = scenario.out / "drag me.txt"
    source.write_text("not pasted\n")
    received = scenario.out / "received"
    scenario.start_gui([sys.executable, "-c", READER, received])
    wait_for("the reader to start", received.exists, 60)
    scenario.drag(source)
    assert b"drag-end succeeded" in scenario.check_source(), read(scenario.source_log)
    want = str(source).replace(" ", "\\ ").encode() + b" "
    wait_for("the paste", lambda: len(read(received)) >= len(want))
    time.sleep(0.5)
    assert read(received) == want, f"got {read(received)!r}, want {want!r}"
    print(f"pasted {want!r}")


def manager_ready(manager):
    assert manager.poll() is None, f"openbox exited with {manager.returncode}"
    return "window id" in run("xprop", "-root", "_NET_SUPPORTING_WM_CHECK").stdout


def main():
    gui, kitten, out = (str(Path(arg).resolve()) for arg in sys.argv[1:])
    failures = []
    wait_for("the X server", lambda: run("xprop", "-root").returncode == 0)
    with subprocess.Popen(["openbox"]) as manager:
        try:
            wait_for("openbox", lambda: manager_ready(manager))
            for test in (protocol_drop, legacy_paste):
                name = test.__name__.replace("_", "-")
                scenario, started = Scenario(gui, Path(out), name), time.monotonic()
                try:
                    test(scenario, kitten)
                    print(read(scenario.source_log).decode())
                    print(f"PASS {name} in {time.monotonic() - started:.1f}s", flush=True)
                except (
                    AssertionError,
                    LookupError,
                    OSError,
                    RuntimeError,
                    subprocess.SubprocessError,
                ):
                    traceback.print_exc(file=sys.stdout)
                    scenario.diagnose()
                    failures.append(name)
                    print(f"FAIL {name}", flush=True)
                finally:
                    scenario.stop()
        finally:
            manager.kill()
    sys.exit(f"failed: {', '.join(failures)}" if failures else 0)


if __name__ == "__main__":
    main()
