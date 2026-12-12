"""Run under dbus-run-session and xvfb-run with the image's Python dependencies."""

import os
import secrets
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

import dbus.service
from dbus.mainloop.glib import DBusGMainLoop
from gi.repository import GLib
from Xlib import X, XK, Xatom, display
from Xlib.ext import xtest
from Xlib.protocol.event import ClientMessage

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "root/usr/local/libexec"))
import wechat_attachments as source


class Response(dbus.service.Object):
    @dbus.service.signal(source.REQUEST, signature="ua{sv}")
    def Response(self, code, values):
        pass


class Chooser(dbus.service.Object):
    @dbus.service.method(source.CHOOSER, in_signature="ssa{sv}", out_signature="o", sender_keyword="sender")
    def OpenFile(self, parent, title, options, sender):
        self.requests.append(title)
        path = f"{source.PORTAL}/request/{sender[1:].replace('.', '_')}/{options['handle_token']}"
        result = Response(self.connection, path)
        if title in ("WeChat:paste", "WeChat:drop"):
            batch = self.folder / secrets.token_hex(16)
            batch.mkdir(parents=True)
            files = [batch / "sample #1.pdf", batch / "文件.txt"]
            for file in files:
                file.write_text("test")
            self.uris = [file.as_uri() for file in files]
            GLib.idle_add(result.Response, 0, {"uris": dbus.Array(self.uris, signature="s")})
        else:
            GLib.idle_add(result.Response, 1, {})
        return path


class Session(unittest.TestCase):
    def wait(self, test):
        deadline = time.monotonic() + 4
        while time.monotonic() < deadline:
            while GLib.MainContext.default().iteration(False):
                pass
            if result := test():
                return result
            time.sleep(.01)
        self.fail(f"Timeout, requests {self.chooser.requests}, helper status {self.helper.poll()}")

    def next_event(self, event_type, name=None):
        def read():
            while self.x.pending_events():
                event = self.x.next_event()
                if event.type == event_type and (not name or event.client_type == self.atom(name)):
                    return event
        return self.wait(read)

    def key(self, sym):
        for kind in (X.KeyPress, X.KeyRelease):
            xtest.fake_input(self.x, kind, self.x.keysym_to_keycode(sym))
        self.x.sync()

    def read_files(self, selection):
        prop = self.atom("urls")
        self.window.convert_selection(self.atom(selection), self.atom(source.URI), prop, X.CurrentTime)
        self.x.flush()
        self.assertEqual(self.next_event(X.SelectionNotify).property, prop)
        urls = self.window.get_full_property(prop, self.atom(source.URI)).value.decode().splitlines()
        self.assertEqual(urls, self.chooser.uris)

    def test_clipboard_and_drop(self):
        DBusGMainLoop(set_as_default=True)
        bus = dbus.SessionBus()
        name = dbus.service.BusName(source.DESKTOP, bus=bus, do_not_queue=True)
        self.chooser = Chooser(name, source.PORTAL)
        self.chooser.requests = []
        self.x = display.Display()
        self.atom = self.x.intern_atom
        root = self.x.screen().root
        self.window = root.create_window(0, 0, 300, 200, 0, X.CopyFromParent)
        self.window.set_wm_class("wechat", "wechat")
        self.window.change_property(self.atom("XdndAware"), Xatom.ATOM, 32, [5])
        self.window.map()
        self.window.set_input_focus(X.RevertToParent, X.CurrentTime)
        self.window.warp_pointer(137, 91)
        self.x.sync()
        with tempfile.TemporaryDirectory(dir=os.environ.get("XDG_RUNTIME_DIR")) as runtime:
            self.chooser.folder = Path(runtime) / "selkies-file-dialogs"
            self.initial_names = len(bus.list_names())
            self.helper = subprocess.Popen([sys.executable, "-B", source.__file__],
                                           env=dict(os.environ, XDG_RUNTIME_DIR=runtime))
            try:
                self.wait(lambda: len(bus.list_names()) > self.initial_names)
                time.sleep(.15)
                self.key(XK.XK_F9)
                self.wait(lambda: len(self.chooser.requests) == 2)
                self.assertTrue(self.chooser.requests[1].startswith("WeChat:ready:"))
                self.read_files("CLIPBOARD")
                self.key(XK.XK_F8)
                enter = self.next_event(X.ClientMessage, "XdndEnter")
                owner = self.x.create_resource_object("window", enter.data[1][0])
                position = self.next_event(X.ClientMessage, "XdndPosition")
                self.assertEqual(position.data[1][2], (137 << 16) | 91)
                for kind in ("XdndStatus", "XdndFinished"):
                    copy = self.atom("XdndActionCopy")
                    words = [self.window.id, 1, 0, 0, copy] if kind == "XdndStatus" else [self.window.id, 1, copy, 0, 0]
                    owner.send_event(ClientMessage(window=owner, client_type=self.atom(kind), data=(32, words)))
                    self.x.flush()
                    if kind == "XdndStatus":
                        self.next_event(X.ClientMessage, "XdndDrop")
                        self.read_files("XdndSelection")
                self.wait(lambda: not self.x.get_selection_owner(self.atom("XdndSelection")))
                self.assertEqual(len(self.chooser.requests), 3)
            finally:
                self.helper.terminate()
                self.helper.wait(timeout=3)
                self.x.close()


if __name__ == "__main__":
    unittest.main()
