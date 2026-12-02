"""Compatibility imports for the Open Timing Data format."""

from timing_data.otd import (
    OTD_VERSION,
    ROLES,
    WINDOW_FIELDS,
    ObjectKey as ObjectKey,
    OtdClock,
    OtdFile,
    OtdWindow,
    PinKey as PinKey,
    read_otd,
    write_otd,
    write_otd_windows_csv,
)

__all__ = [
    "OTD_VERSION",
    "ROLES",
    "WINDOW_FIELDS",
    "OtdClock",
    "OtdFile",
    "OtdWindow",
    "read_otd",
    "write_otd",
    "write_otd_windows_csv",
]
