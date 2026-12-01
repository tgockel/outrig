"""Factories for bindings shipped with OutRig."""


def _description(root):
    """Startup context from our own objects, never a hook on an arbitrary hosted library."""
    from .github import GitHub

    if type(root) is GitHub:
        return root._description
    return ""
