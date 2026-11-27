#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.10"
# dependencies = ["duckdb>=1.3"]
#
# [tool.calx]
# name = "duckdb_query"
# description = """Run one read-only DuckDB SQL query over data files in the working \
# directory and get the result as a table. Query files by path, such as \
# FROM 'sales.csv', FROM 'logs/*.parquet', or FROM read_json('events.json'). \
# DESCRIBE FROM 'x.csv' lists a file's columns, and SUMMARIZE FROM 'x.csv' gives \
# per-column statistics: use them before querying a file you have not seen. \
# Only SELECT-style queries run, and only files under the working directory can \
# be read; URLs, writes, and extensions are blocked."""
# exposure = ["private", "untrusted"]
# ask = false
# summary = "sql"
# timeout_seconds = 300
#
# [tool.calx.parameters]
# type = "object"
# required = ["sql"]
# properties.sql = { type = "string", description = "One DuckDB SQL query." }
# properties.max_rows = { type = "integer", description = "Rows to return; default 50, at most 500." }
# ///
"""A calx extension: read-only SQL over local data files with DuckDB.

calx sends the arguments as JSON on stdin and shows the model what this prints.
Try it by hand:

    echo '{"sql": "SUMMARIZE FROM '"'"'data.csv'"'"'"}' | uv run --script duckdb_query.py

The query cannot leave the working directory: DuckDB's own sandbox blocks
other paths, URLs, and loading extensions, and the configuration is locked so
the query cannot undo it. Only SELECT-style statements run, so nothing writes.
"""

import json
import os
import sys

import duckdb

ALLOWED = {duckdb.StatementType.SELECT, duckdb.StatementType.EXPLAIN}
MAX_CELL = 200


def connect(root: str) -> duckdb.DuckDBPyConnection:
    con = duckdb.connect(
        config={
            # httpfs and friends would otherwise load themselves for a URL.
            "autoinstall_known_extensions": False,
            "autoload_known_extensions": False,
        }
    )
    # In this order: the allowed directory must be set before access closes.
    con.execute("SET allowed_directories = $1", [[root]])
    con.execute("SET enable_external_access = false")
    con.execute("SET lock_configuration = true")
    return con


def cell(value: object) -> str:
    text = "NULL" if value is None else str(value)
    text = text.replace("\n", "\\n").replace("|", "\\|")
    return text if len(text) <= MAX_CELL else text[: MAX_CELL - 1] + "…"


def main() -> int:
    args = json.load(sys.stdin)
    sql = args["sql"]
    max_rows = max(1, min(int(args.get("max_rows") or 50), 500))

    statements = duckdb.extract_statements(sql)
    if len(statements) != 1:
        print(f"Send exactly one statement, not {len(statements)}.", file=sys.stderr)
        return 1
    if statements[0].type not in ALLOWED:
        kind = statements[0].type.name
        print(f"Only read-only queries run here, not {kind}.", file=sys.stderr)
        return 1

    con = connect(os.getcwd())
    try:
        cursor = con.execute(sql)
        rows = cursor.fetchmany(max_rows + 1)
    except duckdb.Error as e:
        print(e, file=sys.stderr)
        return 1

    header = [f"{column[0]} ({column[1]})" for column in cursor.description]
    print("| " + " | ".join(header) + " |")
    print("|" + "---|" * len(header))
    for row in rows[:max_rows]:
        print("| " + " | ".join(cell(v) for v in row) + " |")
    if len(rows) > max_rows:
        print(f"\nFirst {max_rows} rows; there are more. Aggregate or add a LIMIT.")
    else:
        print(f"\n{len(rows)} row{'' if len(rows) == 1 else 's'}.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
