import pytest

pytest.importorskip("picard")
pytest.importorskip("pytestqt")  # qtbot fixture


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
