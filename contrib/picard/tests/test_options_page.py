import pytest

pytest.importorskip("picard")
pytest.importorskip("pytestqt")  # qtbot fixture

from pytestqt.qt_compat import qt_api  # noqa: E402

from musefs._core import resolve_config  # noqa: E402


def test_options_page_load_reflects_config(qtbot, plugin):
    plugin.settings["musefs_db"] = "/tmp/seed.db"
    plugin.settings["musefs_bin"] = "musefs"
    plugin.settings["musefs_autoscan"] = True
    plugin.settings["musefs_fields"] = ""

    page = plugin.module.MusefsOptionsPage()
    qtbot.addWidget(page)
    page.load()

    assert page._db.text() == "/tmp/seed.db"
    assert page._autoscan.isChecked() is True


def test_options_page_save_writes_config(qtbot, plugin):
    page = plugin.module.MusefsOptionsPage()
    qtbot.addWidget(page)
    page.load()
    page._db.setText("/tmp/edited.db")
    page._autoscan.setChecked(False)
    page.save()

    assert plugin.settings["musefs_db"] == "/tmp/edited.db"
    assert plugin.settings["musefs_autoscan"] is False


def test_options_start_at_their_defaults(plugin):
    defaults = plugin.module.DEFAULTS
    assert {key: plugin.settings[key] for key in defaults} == defaults


TWO_MAPPINGS = "mymood=mood\ncomment=description"


def _page(qtbot, plugin):
    page = plugin.module.MusefsOptionsPage()
    qtbot.addWidget(page)
    page.load()
    return page


def _type_two_mappings(qtbot, box):
    qtbot.keyClicks(box, "mymood=mood")
    qtbot.keyClick(box, qt_api.QtCore.Qt.Key.Key_Return)
    qtbot.keyClicks(box, "comment=description")


def _paste_two_mappings(qtbot, box):
    qt_api.QtWidgets.QApplication.clipboard().setText(TWO_MAPPINGS)
    box.paste()


@pytest.mark.parametrize("enter", [_type_two_mappings, _paste_two_mappings])
def test_two_field_mappings_are_saved_and_loaded_again(qtbot, plugin, enter):
    page = _page(qtbot, plugin)
    enter(qtbot, page._fields)
    page.save()

    assert plugin.settings["musefs_fields"] == TWO_MAPPINGS
    settings = {key: plugin.settings[key] for key in plugin.module.DEFAULTS}
    assert resolve_config(settings, {}).fields == {"mymood": "mood", "comment": "description"}
    assert _page(qtbot, plugin)._fields.toPlainText() == TWO_MAPPINGS


@pytest.mark.parametrize(
    "stored",
    [
        "comment=a, b",  # a comma is part of the value (#103)
        "comment=comment, mymood=mood",  # perhaps meant as two, but nothing says so
        "comment=a, b\nmymood=mood",
        "comment=liner\u00a0notes\nmymood=mood",  # Qt's toPlainText() makes it a space
        "comment=liner\u2028mymood=mood",  # and this one a newline
    ],
)
def test_a_stored_field_map_is_left_alone(qtbot, plugin, stored):
    plugin.settings["musefs_fields"] = stored
    _page(qtbot, plugin).save()
    assert plugin.settings["musefs_fields"] == stored


def test_enter_in_the_field_map_does_not_accept_the_dialog(qtbot, plugin):
    widgets = qt_api.QtWidgets
    dialog = widgets.QDialog()
    qtbot.addWidget(dialog)
    page = plugin.module.MusefsOptionsPage(dialog)
    page.load()
    ok = widgets.QPushButton("OK", dialog)
    ok.setDefault(True)
    ok.clicked.connect(dialog.accept)
    layout = widgets.QVBoxLayout(dialog)
    layout.addWidget(page)
    layout.addWidget(ok)
    accepted = []
    dialog.accepted.connect(lambda: accepted.append(True))
    dialog.show()

    _type_two_mappings(qtbot, page._fields)
    assert accepted == []
    assert page._fields.toPlainText() == TWO_MAPPINGS

    # Without this, a dialog that no key can accept would pass as well.
    qtbot.keyClick(page._db, qt_api.QtCore.Qt.Key.Key_Return)
    assert accepted == [True]


def test_tab_leaves_the_field_map(qtbot, plugin):
    page = _page(qtbot, plugin)
    page.show()
    page._fields.setFocus()
    qtbot.keyClick(page._fields, qt_api.QtCore.Qt.Key.Key_Tab)
    assert page._fields.toPlainText() == ""
    assert page.focusWidget() is not page._fields


@pytest.mark.parametrize("points", [9, 24])
def test_the_field_map_shows_four_lines_at_any_font_size(qtbot, plugin, points):
    app = qt_api.QtWidgets.QApplication.instance()
    before = app.font()
    font = app.font()
    font.setPointSize(points)
    app.setFont(font)
    try:
        page = _page(qtbot, plugin)
        box = page._fields
        box.setPlainText("a=b\nc=d\ne=f\ng=h")
        page.show()
        assert box.fontInfo().pointSize() == points
        assert box.verticalScrollBar().maximum() == 0
        box.setPlainText("a=b\nc=d\ne=f\ng=h\ni=j")
        assert box.verticalScrollBar().maximum() > 0
    finally:
        app.setFont(before)
