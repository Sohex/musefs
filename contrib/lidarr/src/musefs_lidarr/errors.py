class MusefsLidarrError(Exception):
    """Base class for user-facing Lidarr integration failures."""


class ConfigError(MusefsLidarrError):
    """Configuration or environment variable failure."""


class ImportLinkError(MusefsLidarrError):
    """Import-script link creation failure."""


class LidarrApiError(MusefsLidarrError):
    """Lidarr API failure. ``status`` is the HTTP status Lidarr refused the request with."""

    def __init__(self, message, *, status=None):
        super().__init__(message)
        self.status = status

    @property
    def gone(self) -> bool:
        """Whether Lidarr no longer has what was asked for."""
        return self.status == 404


class LockError(MusefsLidarrError):
    """Another sync has the store, or it cannot be locked."""
