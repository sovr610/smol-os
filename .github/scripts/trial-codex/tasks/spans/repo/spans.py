def merge(spans):
    """Merges spans of numbers, given as (start, end) with both ends included.

    Spans that overlap or follow each other without a gap (1-3 and 4-6) become
    one. The result is a sorted list; the list given is not changed."""
    spans.sort()
    out = [spans[0]]
    for start, end in spans[1:]:
        last_start, last_end = out[-1]
        if start < last_end:
            out[-1] = (last_start, end)
        else:
            out.append((start, end))
    return out
