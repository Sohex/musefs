class MusefsLidarrError(Exception):
    """Base class for user-facing Lidarr integration failures."""


class ConfigError(MusefsLidarrError):
    """Configuration or environment variable failure."""


class ImportLinkError(MusefsLidarrError):
    """Import-script link creation failure."""


class LidarrApiError(MusefsLidarrError):
    """Lidarr API failure."""


class LockError(MusefsLidarrError):
    """Another sync has the store, or it cannot be locked."""
