"""Check an actual coordinator events-export file, including RFC 3339 dates."""

import json
import sys
from pathlib import Path

from jsonschema import Draft202012Validator


def main(path: Path) -> None:
    schema_path = Path(__file__).resolve().parents[2] / "docs/schemas/coordinator-event.v1.schema.json"
    schema = json.loads(schema_path.read_text(encoding="utf-8"))
    Draft202012Validator.check_schema(schema)
    formats = Draft202012Validator.FORMAT_CHECKER
    if formats.conforms("invalid", "date-time"):
        sys.exit("Install rfc3339-validator to enable date-time checks")
    validator = Draft202012Validator(schema, format_checker=formats)
    count = 0
    failures = []
    with path.open(encoding="utf-8") as events:
        for count, line in enumerate(events, 1):
            event = json.loads(line)
            for error in validator.iter_errors(event):
                failures.append(f"line {count} {error.json_path}: {error.message}")
    if not count:
        sys.exit("Empty coordinator export")
    if failures:
        sys.exit("\n".join(failures))
    print(f"Validated {count} coordinator v1 events")


if __name__ == "__main__":
    main(Path(sys.argv[1]))
