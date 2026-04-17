"""Exception mode example: code that spends time handling exceptions.

Exception mode captures samples only when a thread has an active exception,
revealing the hidden cost of exception-heavy control flow.
"""


def parse_value(text):
    """Parse a value, using exceptions for control flow."""
    try:
        return int(text)
    except ValueError:
        pass
    try:
        return float(text)
    except ValueError:
        pass
    return text


def process_batch(items):
    """Process items with frequent lookup failures."""
    cache = {}
    results = []
    for item in items:
        try:
            results.append(cache[item])
        except KeyError:
            value = parse_value(item)
            cache[item] = value
            results.append(value)
    return results


def validate_records(records):
    """Validate records, catching malformed entries."""
    valid = []
    for record in records:
        try:
            if not record:
                raise ValueError("empty record")
            if record.startswith("#"):
                raise ValueError("comment")
            valid.append(record)
        except ValueError:
            pass
    return valid


if __name__ == "__main__":
    # Generate lots of mixed data to trigger many exceptions
    items = []
    for i in range(200_000):
        if i % 3 == 0:
            items.append(str(i))
        elif i % 3 == 1:
            items.append(f"{i}.{i}")
        else:
            items.append(f"item_{i}")

    records = [f"record_{i}" if i % 5 else "" for i in range(500_000)]
    records += [f"# comment {i}" for i in range(100_000)]

    for _ in range(3):
        process_batch(items)
        validate_records(records)
