"""Run the installed Picard as a user would, and sync one file from it.

``test_e2e.py`` runs this in a process of its own, with HOME pointing at a temporary
folder that has the plugin in it. It starts Picard through its ``main()``, enables the
plugin, sets its options on its options page, loads a file, edits it, opens the
context menu over it or its cluster, and picks "Sync to musefs". It exits 0 once the plugin has
reported success.

Usage: picard_driver.py <file> <db> <musefs binary> <cover image> file|cluster
"""

import faulthandler
import logging
import os
import sys
import traceback

AUDIO, DB, MUSEFS, COVER, SELECT = sys.argv[1:]
STEP_MS = 100
LIMIT_MS = 30_000

# That limit needs a Picard that still handles its events. One that does not says where it is
# stuck, and test_e2e.py ends it.
faulthandler.dump_traceback_later(60)

# Picard reads its own command line from here.
sys.argv = ["picard", "--debug", "--stand-alone-instance", "--no-restore", "--no-player"]

from picard import PICARD_VERSION  # noqa: E402
from picard import tagger as picard_tagger  # noqa: E402

V3 = PICARD_VERSION[0] == 3
if V3:
    from PyQt6 import QtCore, QtGui, QtWidgets
else:
    from PyQt5 import QtCore, QtGui, QtWidgets


def finish(code, message):
    print(f"DRIVER: {message}", flush=True)
    # Not a clean shutdown: what the plugin did is on disk by now, and quitting can
    # ask about unsaved changes.
    os._exit(code)


class Reports(logging.Handler):
    """The plugin says how a sync went in Picard's log."""

    def emit(self, record):
        message = record.getMessage()
        if message.startswith("musefs: synced="):
            finish(0, message)
        if message.startswith("musefs: ") and record.levelno >= logging.ERROR:
            finish(1, message)


def enable_plugin(tagger):
    """As the plugin list in the options does."""
    if not V3:
        from picard import config

        assert [p.module_name for p in tagger.pluginmanager.plugins] == ["musefs"]
        config.setting["enabled_plugins"] = ["musefs"]
        return
    manager = tagger.get_plugin_manager()
    (plugin,) = manager.plugins
    manager.enable_plugin(plugin)


def options_page():
    if V3:
        from picard.extension_points.options_pages import ext_point_options_pages as pages
    else:
        from picard.ui.options import _pages as pages
    (page,) = [p for p in pages if p.__module__ == "picard.plugins.musefs"]
    return page()


def configure():
    page = options_page()
    page.load()
    assert page._autoscan.isChecked(), "autoscan is on by default"
    page._db.setText(DB)
    page._bin.setText(MUSEFS)
    page.save()


def edit(file):
    from picard.coverart.image import CoverArtImage

    file.metadata["title"] = "Retagged"
    file.metadata["musicbrainz_recordingid"] = "11111111-1111-4111-8111-111111111111"
    with open(COVER, "rb") as f:
        file.metadata.images.append(CoverArtImage(data=f.read(), types=["front"], comment="cover"))
    file.update()


def find_action(menu):
    for action in menu.actions():
        if action.text() == "Sync to musefs":
            return action
        if action.menu():
            found = find_action(action.menu())
            if found:
                return found
    return None


def open_context_menu(obj):
    item = obj.ui_item if V3 else obj.item
    view = item.treeWidget()
    parent = item.parent()
    while parent:
        parent.setExpanded(True)
        parent = parent.parent()
    view.clearSelection()
    view.setCurrentItem(item)
    view.scrollToItem(item)
    pos = view.visualItemRect(item).center()
    event = QtGui.QContextMenuEvent(
        QtGui.QContextMenuEvent.Reason.Mouse if V3 else QtGui.QContextMenuEvent.Mouse,
        pos,
        view.viewport().mapToGlobal(pos),
    )
    # This returns when the menu closes; `pick` runs meanwhile.
    QtWidgets.QApplication.sendEvent(view.viewport(), event)


def pick():
    menu = QtWidgets.QApplication.activePopupWidget()
    if menu is None:
        return False
    action = find_action(menu)
    if action is None:
        finish(1, "the context menu has no 'Sync to musefs'")
    action.trigger()
    menu.close()
    return True


def step(name):
    print(f"DRIVER: {name}", flush=True)


def steps(tagger):
    """One step per tick; each yields until what it waits for is there."""
    step("enable the plugin")
    enable_plugin(tagger)
    step("set its options")
    configure()
    step("load the file")
    tagger.add_files([AUDIO])
    while not tagger.files:
        yield
    (file,) = tagger.files.values()
    normal = file.State.NORMAL if V3 else file.NORMAL
    while file.state != normal:
        yield
    step("edit it")
    edit(file)
    yield
    step("open the context menu")
    selected = file if SELECT == "file" else file.parent_item if V3 else file.parent
    QtCore.QTimer.singleShot(0, lambda: open_context_menu(selected))
    while not pick():
        yield
    step("wait for the sync")
    while True:  # until Reports hears from the plugin
        yield


def drive(tagger):
    running = steps(tagger)

    def tick():
        try:
            next(running)
        except BaseException:
            traceback.print_exc()
            finish(1, "failed")
        # Not a repeating timer: Picard processes events inside its own calls, and a
        # tick there would re-enter the step that made the call.
        QtCore.QTimer.singleShot(STEP_MS, tick)

    # Before the first step, which may be the one that does not return.
    QtCore.QTimer.singleShot(LIMIT_MS, lambda: finish(1, "timed out"))
    tick()


original_run = picard_tagger.Tagger.run


def run(self):
    from picard.config import get_config

    # What a first start shows waits for a click. Picard opens it a moment after its window,
    # which on a slow machine is inside one of the steps here.
    get_config().setting["show_new_user_dialog"] = False
    if V3:
        get_config().persist["setup_wizard_completed"] = True
    logging.getLogger("main").addHandler(Reports())
    QtCore.QTimer.singleShot(0, lambda: drive(self))
    return original_run(self)


picard_tagger.Tagger.run = run
picard_tagger.main(autoupdate=False)
