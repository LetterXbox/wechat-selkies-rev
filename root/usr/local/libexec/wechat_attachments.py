#!/usr/bin/python3 -B
"""Offer portal uploads to the foreground WeChat client on F8 or F9."""

import os
import re
import secrets
import stat
from dataclasses import dataclass
from pathlib import Path
from urllib.parse import unquote

import dbus
from dbus.mainloop.glib import DBusGMainLoop
from gi.repository import GLib
from Xlib import X, XK, Xatom, display, error
from Xlib.protocol.event import ClientMessage, SelectionNotify

DESKTOP = "org.freedesktop.portal.Desktop"
PORTAL = "/org/freedesktop/portal/desktop"
REQUEST = "org.freedesktop.portal.Request"
CHOOSER = "org.freedesktop.portal.FileChooser"
URI = "text/uri-list"
COPIED = "x-special/gnome-copied-files"
ATOMS = (
    URI, COPIED, "CLIPBOARD", "TARGETS", "TIMESTAMP", "XdndAware",
    "XdndSelection", "XdndActionCopy", "XdndEnter", "XdndPosition",
    "XdndStatus", "XdndLeave", "XdndDrop", "XdndFinished",
)


def existing_dialogs(root):
    if not root.is_absolute() or root.resolve() != root:
        raise ValueError("Invalid runtime directory")
    try:
        return set(os.listdir(root))
    except FileNotFoundError:
        return set()


def validate(root, previous, uris):
    if not isinstance(uris, list) or not 1 <= len(uris) <= 64:
        raise ValueError("Missing upload")
    dialog = None
    seen = set()
    for uri in uris:
        if not isinstance(uri, str) or not uri.startswith("file:///"):
            raise ValueError("Expected a local file URI")
        name = unquote(uri[7:], errors="strict")
        if re.search(r"[\x00-\x1f\x7f-\x9f\\]", name):
            raise ValueError("Invalid filename")
        path = Path(name)
        folder = path.parent
        if (path.as_uri() != uri or folder.parent != root
                or not re.fullmatch("[0-9a-f]{32}", folder.name)
                or folder.name in previous or dialog not in (None, folder.name)
                or uri in seen):
            raise ValueError("Invalid upload batch")
        info = path.lstat()
        if (not stat.S_ISREG(info.st_mode) or info.st_nlink != 1
                or info.st_uid != os.geteuid() or path.resolve(strict=True) != path):
            raise ValueError("Expected a regular upload")
        seen.add(uri)
        dialog = folder.name
    return dialog


class Portal:
    def __init__(self, bus):
        self.bus = bus
        self.sender = bus.get_unique_name().lstrip(":").replace(".", "_")
        self.path = None
        bus.add_signal_receiver(self.response, "Response", REQUEST, DESKTOP,
                                path_keyword="path")

    def open(self, title, callback=None):
        token = "wechat" + secrets.token_hex(16)
        path = f"{PORTAL}/request/{self.sender}/{token}"
        options = {"multiple": dbus.Boolean(True), "handle_token": dbus.String(token)}
        if callback:
            self.path = path
            self.callback = callback
            self.timer = GLib.timeout_add_seconds(900, self.expire)
        try:
            self.bus.call_async(
                DESKTOP, PORTAL, CHOOSER, "OpenFile", "ssa{sv}",
                ("", "WeChat:" + title, options),
                lambda handle: self.failed(path) if handle != path else None,
                lambda exc: self.failed(path), timeout=5,
            )
        except dbus.DBusException:
            self.failed(path)

    def failed(self, path):
        self.response(2, {}, path)

    def cancel(self):
        path = self.path
        if path:
            if self.timer:
                GLib.source_remove(self.timer)
            self.path = self.callback = None
            try:
                self.bus.call_async(DESKTOP, path, REQUEST, "Close", "", (), None, None)
            except dbus.DBusException:
                pass

    def expire(self):
        callback = self.callback
        self.timer = None
        self.cancel()
        callback(None)
        return False

    def response(self, code, results, path):
        if self.path != path:
            return
        self.path = None
        if self.timer:
            GLib.source_remove(self.timer)
        callback, self.callback = self.callback, None
        callback(results.get("uris") if code == 0 else None)


@dataclass
class Transfer:
    mode: str
    window: object
    key: object
    previous: set
    version: int = 0
    dialog: str = ""
    uris: list | None = None
    owner: object = None
    selection: int = 0
    entered: bool = False
    dropped: bool = False
    served: bool = False
    timer: int = 0


class Source:
    def __init__(self, connection, portal, runtime):
        self.x = connection
        self.root = connection.screen().root
        self.portal = portal
        self.uploads = runtime / "selkies-file-dialogs"
        self.atom = {name: connection.intern_atom(name) for name in ATOMS}
        self.active = None
        self.keys = {connection.keysym_to_keycode(XK.XK_F8): "drop",
                     connection.keysym_to_keycode(XK.XK_F9): "paste"}

    def grab(self):
        if 0 in self.keys:
            raise RuntimeError("Missing attachment key")
        failed = error.CatchError()
        for key in self.keys:
            for locks in (0, X.LockMask, X.Mod2Mask, X.LockMask | X.Mod2Mask):
                self.root.grab_key(key, locks, False, X.GrabModeAsync, X.GrabModeAsync,
                                   onerror=failed)
        self.x.sync()
        if failed.get_error():
            raise RuntimeError("Cannot grab attachment keys")

    def foreground(self):
        window = self.x.get_input_focus().focus
        while window not in (X.NONE, X.PointerRoot, self.root):
            wm_class = window.get_wm_class()
            if wm_class:
                return window if wm_class[1].lower() == "wechat" else None
            window = window.query_tree().parent
        return None

    def drop_version(self, window, key):
        if key.root_x < 0 or key.root_y < 0:
            return 0
        current = self.root
        while current and current != window:
            current = current.translate_coords(self.root, key.root_x, key.root_y).child
        if not current:
            return 0
        prop = window.get_property(self.atom["XdndAware"], Xatom.ATOM, 0, 1)
        if not prop or prop.format != 32 or not prop.value or prop.value[0] < 3:
            return 0
        return min(prop.value[0], 5)

    def begin(self, key):
        mode = self.keys.get(key.detail)
        if (not mode or key.send_event or key.window != self.root or not key.same_screen
                or key.state & ~(X.LockMask | X.Mod2Mask)):
            return
        if self.active and self.active.dropped:
            return
        window = self.foreground()
        if not window:
            return
        version = self.drop_version(window, key) if mode == "drop" else 0
        if mode == "drop" and not version:
            return
        previous = existing_dialogs(self.uploads)
        if self.active:
            self.end(self.active.mode == "paste" and self.active.served)
        self.active = Transfer(mode, window, key, previous, version)
        self.portal.open(mode, self.answer)

    def answer(self, uris):
        transfer = self.active
        try:
            transfer.dialog = validate(self.uploads, transfer.previous, uris)
            transfer.previous.clear()
            transfer.uris = uris
            if sum(len(uri) + 2 for uri in uris) + 32 > self.x.display.info.max_request_length * 4:
                raise ValueError("Selection exceeds X11 request limit")
            self.check_target(transfer)
            transfer.owner = self.root.create_window(0, 0, 1, 1, 0, X.CopyFromParent)
            transfer.selection = self.atom["XdndSelection" if transfer.version else "CLIPBOARD"]
            transfer.owner.set_selection_owner(transfer.selection, transfer.key.time)
            if self.x.get_selection_owner(transfer.selection) != transfer.owner:
                raise ValueError("Selection unavailable")
            if transfer.version:
                key = transfer.key
                position = (key.root_x << 16) | key.root_y
                self.message("XdndEnter", transfer.version << 24, self.atom[URI], 0, 0)
                transfer.entered = True
                self.message("XdndPosition", 0, position, key.time, self.atom["XdndActionCopy"])
            else:
                self.portal.open("ready:" + transfer.dialog)
            transfer.timer = GLib.timeout_add_seconds(15, self.expire)
        except (ValueError, OSError, error.XError):
            self.end(False)
        self.drain()

    def check_target(self, transfer):
        if self.foreground() != transfer.window:
            raise ValueError("Focus changed")
        if transfer.owner and self.x.get_selection_owner(transfer.selection) != transfer.owner:
            raise ValueError("Selection lost")
        if transfer.version and self.drop_version(transfer.window, transfer.key) != transfer.version:
            raise ValueError("Drop target changed")

    def message(self, name, *words):
        transfer = self.active
        transfer.window.send_event(ClientMessage(
            window=transfer.window, client_type=self.atom[name],
            data=(32, [transfer.owner.id, *words])))

    def client_message(self, event):
        transfer = self.active
        fmt, words = event.data
        if (not transfer.version or event.window != transfer.owner
                or fmt != 32 or words[0] != transfer.window.id):
            return
        copy = self.atom["XdndActionCopy"]
        if event.client_type == self.atom["XdndStatus"] and not transfer.dropped:
            if not (words[1] & 1) or words[4] != copy:
                self.end(False)
                return
            self.check_target(transfer)
            self.message("XdndDrop", 0, transfer.key.time, 0, 0)
            transfer.dropped = True
        elif event.client_type == self.atom["XdndFinished"] and transfer.dropped:
            success = transfer.version < 5 or (words[1] & 1 and words[2] == copy)
            self.end(transfer.served and success)

    def selection(self, event):
        transfer = self.active
        if (event.send_event or event.owner != transfer.owner
                or event.selection != transfer.selection):
            return
        prop = event.property or event.target
        requestor = event.requestor
        mask = self.x.display.info.resource_id_mask
        same_client = (requestor.id & ~mask) == (transfer.window.id & ~mask)
        types = [self.atom["TARGETS"], self.atom["TIMESTAMP"], self.atom[URI]]
        if not transfer.version:
            types.append(self.atom[COPIED])
        if not same_client or event.target not in types:
            prop = X.NONE
        elif event.target == self.atom["TARGETS"]:
            requestor.change_property(prop, Xatom.ATOM, 32, types)
        elif event.target == self.atom["TIMESTAMP"]:
            requestor.change_property(prop, Xatom.INTEGER, 32, [transfer.key.time])
        else:
            try:
                self.check_target(transfer)
                validate(self.uploads, set(), transfer.uris)
            except (ValueError, OSError, error.XError):
                prop = X.NONE
                self.end(False)
            else:
                if event.target == self.atom[URI]:
                    data = "\r\n".join(transfer.uris) + "\r\n"
                else:
                    data = "copy\n" + "\n".join(transfer.uris)
                requestor.change_property(prop, event.target, 8, data.encode("ascii"))
                transfer.served = True
        requestor.send_event(SelectionNotify(
            time=event.time, requestor=requestor, selection=event.selection,
            target=event.target, property=prop))

    def expire(self):
        self.active.timer = 0
        self.end(self.active.mode == "paste" and self.active.served)
        self.drain()
        return False

    def end(self, success):
        self.portal.cancel()
        transfer = self.active
        if transfer.timer:
            GLib.source_remove(transfer.timer)
        if transfer.owner:
            if transfer.entered and not transfer.dropped:
                self.message("XdndLeave", 0, 0, 0, 0)
            transfer.owner.destroy()
        self.active = None
        if not success and transfer.dialog:
            self.portal.open("error:" + transfer.dialog)

    def dispatch(self, event):
        if event.type == X.KeyPress:
            self.begin(event)
        elif self.active and self.active.owner:
            if event.type == X.ClientMessage:
                self.client_message(event)
            elif event.type == X.SelectionRequest:
                self.selection(event)
            elif (event.type == X.SelectionClear and not event.send_event
                  and event.window == self.active.owner and event.atom == self.active.selection):
                self.end(self.active.mode == "paste" and self.active.served)

    def drain(self):
        while True:
            self.x.flush()
            if not self.x.pending_events():
                return
            try:
                self.dispatch(self.x.next_event())
            except (ValueError, OSError, error.XError):
                if self.active:
                    self.end(False)

    def readable(self, fd, condition):
        if condition & (GLib.IO_HUP | GLib.IO_ERR):
            self.loop.quit()
            return False
        self.drain()
        return True

    def run(self):
        self.grab()
        self.loop = GLib.MainLoop()
        GLib.io_add_watch(self.x.fileno(), GLib.PRIORITY_DEFAULT,
                          GLib.IO_IN | GLib.IO_HUP | GLib.IO_ERR, self.readable)
        self.drain()
        self.loop.run()


if __name__ == "__main__":
    if os.geteuid() == 0:
        raise SystemExit("Run as the desktop user")
    DBusGMainLoop(set_as_default=True)
    Source(display.Display(), Portal(dbus.SessionBus()), Path(os.environ["XDG_RUNTIME_DIR"])).run()
