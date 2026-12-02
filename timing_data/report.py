"""Reports that use only the shared timing-data model."""

import csv
import json
from typing import TextIO

from .clock_data import ClockData, ObjectKey


def write_clock_roles_csv(
    data: ClockData,
    stream: TextIO,
    *,
    include_domains: bool = True,
) -> None:
    """Write one CSV row per net, pin, or instance with its role.

    Domain names are written as a JSON array in the domains column. An empty
    field means the source did not supply domains for the object.
    """
    writer = csv.writer(stream, lineterminator="\n")
    header = ["kind", "instance", "name", "role"]
    if include_domains:
        header.append("domains")
    writer.writerow(header)

    def row(kind: str, instance: str, name: str, role: str, key: ObjectKey) -> list[str]:
        fields = [kind, instance, name, role]
        if include_domains:
            domains = data.domains.get(key)
            fields.append("" if domains is None else json.dumps(domains, ensure_ascii=False))
        return fields

    writer.writerows(row("net", "", name, role, name) for name, role in data.nets.items())
    writer.writerows(
        row("pin", instance, pin, role, (instance, pin))
        for (instance, pin), role in data.pins.items()
    )
    writer.writerows(
        row("instance", name, "", role, name) for name, role in data.instances.items()
    )
