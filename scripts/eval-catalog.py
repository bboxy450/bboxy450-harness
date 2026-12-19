# Copyright 2026 Boxy (bboxy450) and contributors.
# SPDX-License-Identifier: LicenseRef-bboxy450-Software-License-1.0-Draft
# Project: bboxy450-harness — https://github.com/bboxy450/bboxy450-harness
# License: https://github.com/bboxy450/bboxy450-harness/blob/main/LICENSE
# Credit copied/adapted/translated reuse accurately; independent inspiration credit requested.
# Policy: https://github.com/bboxy450/bboxy450-harness/blob/main/ATTRIBUTION.md
"""Run in the seat's python_execute via runpy.run_path, then export(tools, path).
Only schemas go to the isolated fixture. Never pass a launcher or its environment.
"""
import json
from pathlib import Path


def export(tools, path):
    catalog = {}
    for server in tools.servers():
        name = server["name"]
        if not server["ready"] or name in catalog:
            raise ValueError(f"missing or duplicate MCP server {name}")
        items = []
        cursor = None
        while True:
            page = tools.tools(name, cursor=cursor)
            if page["generation"] != server["generation"]:
                raise ValueError(f"MCP server changed during export: {name}")
            items.extend({k: t[k] for k in ("name", "inputSchema", "description") if k in t}
                         for t in page["tools"])
            cursor = page.get("next_cursor")
            if not cursor:
                break
        if not items or len(items) != server["tool_count"]:
            raise ValueError(f"incomplete MCP catalog: {name}")
        catalog[name] = items
    if not catalog:
        raise ValueError("no MCP servers")
    Path(path).write_text(json.dumps(catalog))
    return {name: len(items) for name, items in catalog.items()}
