UNITS = {"B": 1, "K": 1024, "M": 1024**2, "G": 1024**3}


def format_size(n):
    """1536 -> "1.5K", 10 -> "10B"."""
    for unit in ("G", "M", "K"):
        if n >= UNITS[unit]:
            return f"{n / UNITS[unit]:.1f}{unit}"
    return f"{n}B"


def parse_size(text):
    """The number of bytes in a size a person wrote: "10", "10B", "1.5K",
    "2 mb", "3GB". Upper and lower case mean the same, "KB" is "K", and there
    may be spaces before, after and in front of the unit. The result is an int.
    Anything else, a negative number too, is a ValueError."""
    raise NotImplementedError
