import importlib
import sys

import pytest

pytest.importorskip("picard")


def test_plugin_imports_with_picard_present():
    from picard import PICARD_VERSION

    import musefs

    assert musefs._PICARD == PICARD_VERSION.major


def test_adapter_symbols_defined():
    import musefs

    assert hasattr(musefs, "MusefsSync")
    assert hasattr(musefs, "MusefsOptionsPage")
    assert callable(musefs._do_sync)


def test_an_unknown_picard_is_reported(monkeypatch):
    """Not taken for a machine without Picard: that registers nothing and says so to
    nobody, which is how the plugin failed on Picard 3."""
    import picard

    monkeypatch.setattr(picard, "PICARD_VERSION", (4, 0, 0))
    monkeypatch.delitem(sys.modules, "musefs")
    with pytest.raises(ImportError, match="Picard 2 and 3, not 4"):
        importlib.import_module("musefs")
