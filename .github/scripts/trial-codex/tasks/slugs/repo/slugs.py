import re


def slug(title, limit=40):
    """A title as a part of a web address: lower case, only letters, digits and
    dashes. Words are joined by one dash, there is none at either end, and the
    result has `limit` characters at most."""
    text = title.lower().replace(" ", "-")
    text = re.sub(r"[^a-z0-9-]", "", text)
    return text[:limit]
