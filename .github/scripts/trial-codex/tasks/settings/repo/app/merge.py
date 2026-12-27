def merge(base, over):
    """`base` with the values of `over` on top. Tables (dicts) in both are
    merged in the same way."""
    out = base
    for key, value in over.items():
        if isinstance(value, dict) and isinstance(out.get(key), dict):
            out[key] = merge(out[key], value)
        else:
            out[key] = value
    return out
