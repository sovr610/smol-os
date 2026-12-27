from app.merge import merge

DEFAULTS = {
    "theme": "dark",
    "editor": {"tabs": 4, "wrap": False},
    "keys": {"quit": "q"},
}


def load(user):
    """The settings of a user: the defaults, with what the user wrote on top."""
    return merge(DEFAULTS, user)
