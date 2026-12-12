"""Offline portal and X11 tests. No display or session bus required."""

import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock, patch

from Xlib import X, XK, Xatom
from Xlib.protocol.event import ClientMessage, KeyPress, SelectionClear, SelectionRequest
from Xlib.xobject.drawable import Window

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "root/usr/local/libexec"))
import wechat_attachments as app

DIALOG = "a1" * 16


class Uploads(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.runtime = Path(temp.name).resolve()
        self.root = self.runtime / "selkies-file-dialogs"
        self.folder = self.root / DIALOG

    def upload(self, name="report #% 中文.txt", folder=None):
        path = (folder or self.folder) / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.touch()
        return path.as_uri()


class ValidationTests(Uploads):
    def test_new_batch_only(self):
        previous = app.existing_dialogs(self.root)
        uris = [self.upload(), self.upload("résumé.pdf")]
        self.assertEqual(app.validate(self.root, previous, uris), DIALOG)
        with self.assertRaises(ValueError):
            app.validate(self.root, app.existing_dialogs(self.root), uris)

    def test_invalid_paths_and_mixed_batches(self):
        uri = self.upload("ok")
        for uris in (
            None, [], uri, [1], [uri, uri], [uri, self.upload("x", self.root / ("b" * 32))],
            [self.upload("x", self.root / DIALOG.upper())], [self.upload("x", self.runtime / DIALOG)],
            [self.upload("nested/x")], [self.folder.as_uri()], [self.upload("x\ny")],
            [self.upload("x\x7fy")], [self.upload("x\x85y")], [self.upload("x\\y")],
            [uri + "%00"], [uri + "%FF"], [uri + "?query"], [uri + "#fragment"],
            [uri.replace("/ok", "/%6Fk")], [uri.replace("/ok", "/../" + DIALOG + "/ok")],
            [uri.replace("file://", "file://host")], [uri.replace("file:", "https:")],
            [uri.replace("/ok", "/./ok")], [uri.replace("/ok", "%2Fok")],
            [uri, uri + ".missing"], [self.upload(str(i)) for i in range(65)],
        ):
            with self.subTest(uris=uris), self.assertRaises((ValueError, OSError)):
                app.validate(self.root, set(), uris)

    def test_links_and_non_regular_files(self):
        outside = self.runtime / "elsewhere"
        self.upload("file", outside)
        self.root.mkdir()
        self.folder.symlink_to(outside)
        uri = (self.folder / "file").as_uri()
        with self.assertRaises(ValueError):
            app.validate(self.root, set(), [uri])
        self.folder.unlink()
        self.folder.mkdir()
        link = self.folder / "file"
        link.symlink_to(outside / "file")
        with self.assertRaises(ValueError):
            app.validate(self.root, set(), [uri])
        link.unlink()
        link.hardlink_to(outside / "file")
        with self.assertRaises(ValueError):
            app.validate(self.root, set(), [uri])
        link.unlink()
        link.mkdir()
        with self.assertRaises(ValueError):
            app.validate(self.root, set(), [uri])


class TransferTests(Uploads):
    def setUp(self):
        super().setUp()
        self.glib = self.enterContext(patch.object(app, "GLib"))
        self.glib.timeout_add_seconds.return_value = 1
        self.bus = Mock()
        self.bus.get_unique_name.return_value = ":1.42"
        self.portal = app.Portal(self.bus)
        self.x = Mock()
        self.x.display.info.max_request_length = 65535
        self.x.display.info.resource_id_mask = 0x1FFFFF
        self.x.intern_atom.side_effect = iter(range(101, 101 + len(app.ATOMS)))
        self.x.keysym_to_keycode.side_effect = {XK.XK_F8: 74, XK.XK_F9: 75}.get
        self.x.pending_events.return_value = 0
        self.screen = Window(None, 100)
        self.target = Window(None, 0x200001)
        self.hidden = Window(None, 0x200002)
        self.owner = Window(None, 0x400001)
        self.x.screen.return_value.root = self.screen
        self.x.get_input_focus.return_value.focus = self.target
        self.target.get_wm_class = Mock(return_value=("wechat", "WeChat"))
        self.target.get_property = Mock(return_value=SimpleNamespace(format=32, value=[5]))
        self.screen.translate_coords = Mock(return_value=SimpleNamespace(child=self.target))
        self.screen.create_window = Mock(return_value=self.owner)
        self.screen.grab_key = Mock()
        self.owner.set_selection_owner = Mock()
        self.owner.destroy = Mock()
        self.x.get_selection_owner.return_value = self.owner
        self.target.send_event = Mock()
        self.hidden.send_event = Mock()
        self.hidden.change_property = Mock()
        self.source = app.Source(self.x, self.portal, self.runtime)
        self.atom = self.source.atom

    def press(self, key=75, state=0):
        return KeyPress(time=1234, root=self.screen, window=self.screen, child=self.target,
                        root_x=500, root_y=270, event_x=500, event_y=270,
                        detail=key, state=state, same_screen=1)

    def titles(self):
        return [call.args[5][1] for call in self.bus.call_async.call_args_list
                if call.args[3] == "OpenFile"]

    def answer(self):
        uris = [self.upload(), self.upload("other.txt")]
        self.portal.response(0, {"uris": uris}, self.portal.path)
        return uris

    def selection(self, name, prop=300):
        return SelectionRequest(
            time=1235, owner=self.owner, requestor=self.hidden, selection=self.source.active.selection,
            target=self.atom[name], property=prop)

    def received(self):
        return [(call.args[0].client_type, call.args[0].data[1])
                for call in self.target.send_event.call_args_list]

    def status(self, accepted=1, window=None):
        return ClientMessage(window=self.owner, client_type=self.atom["XdndStatus"],
                             data=(32, [(window or self.target).id, accepted, 0, 0,
                                        self.atom["XdndActionCopy"]]))

    def finished(self, accepted=1):
        return ClientMessage(window=self.owner, client_type=self.atom["XdndFinished"],
                             data=(32, [self.target.id, accepted, self.atom["XdndActionCopy"], 0, 0]))

    def test_grabs_and_gesture_guards(self):
        self.source.grab()
        self.assertEqual({(c.args[0], c.args[1]) for c in self.screen.grab_key.call_args_list},
                         {(key, state) for key in (74, 75) for state in (0, 2, 16, 18)})
        self.source.dispatch(self.press(73))
        self.source.dispatch(self.press(75, X.ControlMask))
        synthetic = self.press()
        synthetic._data["send_event"] = True
        self.source.dispatch(synthetic)
        self.screen.translate_coords.return_value.child = X.NONE
        self.source.dispatch(self.press(74))
        self.screen.translate_coords.return_value.child = self.target
        self.target.get_property.return_value = None
        self.source.dispatch(self.press(74))
        self.target.get_wm_class.return_value = ("wechat", "OtherWeChat")
        self.source.dispatch(self.press())
        self.x.get_input_focus.return_value.focus = X.PointerRoot
        self.source.dispatch(self.press())
        self.bus.call_async.assert_not_called()

    def test_portal_contract_and_early_response(self):
        self.source.dispatch(self.press())
        self.bus.add_signal_receiver.assert_called_once_with(
            self.portal.response, "Response", app.REQUEST, app.DESKTOP, path_keyword="path")
        args = self.bus.call_async.call_args.args
        self.assertEqual(args[:5], (app.DESKTOP, app.PORTAL, app.CHOOSER, "OpenFile", "ssa{sv}"))
        parent, title, options = args[5]
        self.assertEqual((parent, title, options["multiple"]), ("", "WeChat:paste", True))
        path = self.portal.path
        self.assertEqual(path, f"{app.PORTAL}/request/1_42/{options['handle_token']}")
        self.portal.response(1, {}, path + "_other")
        self.assertEqual(self.portal.path, path)
        self.answer()
        args[6](path)
        self.assertEqual(self.titles(), ["WeChat:paste", "WeChat:ready:" + DIALOG])
        self.owner.set_selection_owner.assert_called_once_with(self.atom["CLIPBOARD"], 1234)

    def test_cancel_timeout_stale_response_and_retry(self):
        self.source.dispatch(self.press())
        path = self.portal.path
        self.portal.expire()
        self.assertIsNone(self.source.active)
        self.assertEqual(self.bus.call_async.call_args.args[1:4], (path, app.REQUEST, "Close"))
        self.source.dispatch(self.press())
        self.portal.response(0, {"uris": [self.upload()]}, path)
        self.assertIsNone(self.source.active.owner)
        self.portal.response(1, {}, self.portal.path)
        self.assertIsNone(self.source.active)
        self.source.dispatch(self.press())
        self.bus.call_async.call_args.args[7](Exception())
        self.assertIsNone(self.source.active)
        self.screen.create_window.assert_not_called()

    def test_new_gesture_closes_pending_request(self):
        self.source.dispatch(self.press())
        old = self.portal.path
        self.source.dispatch(self.press(74))
        self.assertNotEqual(old, self.portal.path)
        self.assertEqual(self.bus.call_async.call_args_list[1].args[1:4], (old, app.REQUEST, "Close"))
        self.portal.response(0, {"uris": [self.upload()]}, old)
        self.screen.create_window.assert_not_called()
        self.assertEqual(self.titles(), ["WeChat:paste", "WeChat:drop"])

    def test_clipboard_formats_and_ownership_loss(self):
        self.source.dispatch(self.press())
        uris = self.answer()
        self.source.dispatch(self.selection("TARGETS"))
        self.hidden.change_property.assert_called_with(
            300, Xatom.ATOM, 32, [self.atom[x] for x in ("TARGETS", "TIMESTAMP", app.URI, app.COPIED)])
        self.source.dispatch(self.selection(app.URI, X.NONE))
        self.hidden.change_property.assert_called_with(
            self.atom[app.URI], self.atom[app.URI], 8, ("\r\n".join(uris) + "\r\n").encode())
        self.source.dispatch(self.selection(app.COPIED))
        self.hidden.change_property.assert_called_with(
            300, self.atom[app.COPIED], 8, ("copy\n" + "\n".join(uris)).encode())
        self.assertEqual(self.hidden.send_event.call_args.args[0].property, 300)
        self.source.dispatch(SelectionClear(window=self.owner, atom=self.atom["CLIPBOARD"], time=1250))
        self.owner.destroy.assert_called_once()
        self.assertIsNone(self.source.active)
        self.assertEqual(len(self.titles()), 2)

    def test_no_ready_without_ownership(self):
        self.source.dispatch(self.press())
        self.x.get_selection_owner.return_value = X.NONE
        self.answer()
        self.assertEqual(self.titles(), ["WeChat:paste", "WeChat:error:" + DIALOG])
        self.assertIsNone(self.source.active)

    def test_no_foreign_selection_or_replaced_upload(self):
        self.source.dispatch(self.press())
        self.answer()
        self.hidden.id = 0x800001
        self.source.dispatch(self.selection(app.URI))
        self.assertEqual(self.hidden.send_event.call_args.args[0].property, X.NONE)
        self.hidden.id = 0x200002
        path = self.folder / "other.txt"
        path.unlink()
        path.symlink_to(self.runtime)
        self.source.dispatch(self.selection(app.URI))
        self.hidden.change_property.assert_not_called()
        self.assertEqual(self.titles()[-1], "WeChat:error:" + DIALOG)

    def test_focus_lost_during_upload(self):
        self.source.dispatch(self.press())
        self.x.get_input_focus.return_value.focus = X.NONE
        self.answer()
        self.screen.create_window.assert_not_called()
        self.assertEqual(self.titles()[-1], "WeChat:error:" + DIALOG)

    def test_drop_protocol_and_buffered_status(self):
        self.source.dispatch(self.press(74))
        self.x.pending_events.side_effect = [1, 0]
        self.x.next_event.return_value = self.status()
        self.answer()
        self.screen.translate_coords.assert_called_with(self.screen, 500, 270)
        self.assertEqual(self.received(), [
            (self.atom["XdndEnter"], [self.owner.id, 5 << 24, self.atom[app.URI], 0, 0]),
            (self.atom["XdndPosition"],
             [self.owner.id, 0, 500 << 16 | 270, 1234, self.atom["XdndActionCopy"]]),
            (self.atom["XdndDrop"], [self.owner.id, 0, 1234, 0, 0]),
        ])
        self.source.dispatch(self.status())
        self.assertEqual(len(self.received()), 3)
        self.source.dispatch(self.selection(app.URI))
        self.owner.destroy.assert_not_called()
        self.source.dispatch(self.finished())
        self.owner.destroy.assert_called_once()
        self.assertEqual(self.titles(), ["WeChat:drop"])

    def test_wait_for_matching_status_and_refusal(self):
        self.source.dispatch(self.press(74))
        self.answer()
        self.source.dispatch(self.status(window=self.hidden))
        self.source.dispatch(self.finished())
        self.assertEqual(len(self.received()), 2)
        self.source.dispatch(self.status(accepted=0))
        self.assertEqual(self.received()[-1][0], self.atom["XdndLeave"])
        self.assertEqual(self.titles()[-1], "WeChat:error:" + DIALOG)
        self.assertIsNone(self.source.active)

    def test_focus_lost_before_drop(self):
        self.source.dispatch(self.press(74))
        self.answer()
        self.x.get_input_focus.return_value.focus = X.NONE
        self.x.pending_events.side_effect = [1, 0]
        self.x.next_event.return_value = self.status()
        self.source.drain()
        self.assertEqual(self.received()[-1][0], self.atom["XdndLeave"])
        self.assertEqual(self.titles()[-1], "WeChat:error:" + DIALOG)

    def test_ownership_lost_before_status(self):
        self.source.dispatch(self.press(74))
        self.answer()
        self.x.get_selection_owner.return_value = X.NONE
        self.x.pending_events.side_effect = [1, 0]
        self.x.next_event.return_value = self.status()
        self.source.drain()
        self.assertEqual(self.received()[-1][0], self.atom["XdndLeave"])
        self.assertEqual(self.titles()[-1], "WeChat:error:" + DIALOG)

    def test_drop_timeout_and_retry(self):
        self.source.dispatch(self.press(74))
        self.answer()
        self.source.expire()
        self.assertEqual(self.received()[-1][0], self.atom["XdndLeave"])
        self.assertEqual(self.titles()[-1], "WeChat:error:" + DIALOG)
        self.source.dispatch(self.press(74))
        self.assertEqual(self.titles()[-1], "WeChat:drop")

    def test_rejected_finished(self):
        self.source.dispatch(self.press(74))
        self.answer()
        self.source.dispatch(self.status())
        self.source.dispatch(self.selection(app.URI))
        self.source.dispatch(self.finished(accepted=0))
        self.assertEqual(self.titles()[-1], "WeChat:error:" + DIALOG)
        self.assertIsNone(self.source.active)


if __name__ == "__main__":
    unittest.main()
